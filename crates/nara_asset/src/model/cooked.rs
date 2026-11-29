use std::{collections::TryReserveError, str};

use nara_core::{Affine3A, EntityUuid};
use uuid::Uuid;

use crate::{AssetProductIdentityError, AssetProductRef, cooked::MAX_NPAK_ENTRY_BYTES};

use super::{
    MAX_SKELETON_JOINTS, Material3dAssetError, MeshAssetError, ModelAsset, ModelAssetError,
    ModelNode, ModelPrimitive, ModelSkin, SkeletonAsset, SkeletonAssetError, SkeletonJoint,
};

mod material;
mod mesh;

const VERSION: u16 = 1;
const MODEL_VERSION: u16 = 2;
const SKELETON_MAGIC: &[u8] = b"NSKL";
const MODEL_MAGIC: &[u8] = b"NMDL";
const AFFINE_BYTES: usize = 12 * size_of::<f32>();
const HIERARCHY_ROW_BYTES: usize = size_of::<u32>() + AFFINE_BYTES + size_of::<u16>();
const PRODUCT_BYTES: usize = 32;
const NO_PARENT: u32 = u32::MAX;

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CookedModelAssetError {
    #[error("invalid cooked 3D asset: {0}")]
    InvalidCooked(&'static str),
    #[error("unsupported cooked 3D asset version {0}")]
    UnsupportedVersion(u16),
    #[error("cooked 3D asset exceeds the {MAX_NPAK_ENTRY_BYTES}-byte limit")]
    TooLarge,
    #[error("hierarchy name is {0} bytes long and must fit in a u16 length field")]
    NameTooLong(usize),
    #[error("cooked hierarchy name is not valid UTF-8: {0}")]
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
        let mut bytes = header(SKELETON_MAGIC);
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
        let mut reader = Reader::open(bytes, SKELETON_MAGIC)?;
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
    /// Encodes NMDL v2. A little-endian `u16` version and `u32` node count follow the magic.
    /// Each node starts with its UUID and the parent, transform, and name in NSKL row order.
    /// An optional skin contains the skeleton product, a `u32` joint count, and one `u32`
    /// node index per palette slot. Then a `u32` primitive count precedes each primitive's
    /// mesh product and optional material product. A `u32` animation count precedes the clip
    /// products after the nodes. Products use [`AssetProductRef::to_bytes`]. All integers
    /// are little-endian. Optional fields use a 0/1 presence byte.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, CookedModelAssetError> {
        let mut bytes = [MODEL_MAGIC, &MODEL_VERSION.to_le_bytes()].concat();
        bytes.extend_from_slice(&(self.nodes().len() as u32).to_le_bytes());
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
        Ok(bytes)
    }

    /// Decodes exactly one NMDL v2 payload and validates the hierarchy and product links.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, CookedModelAssetError> {
        let mut reader = Reader::open_version(bytes, MODEL_MAGIC, MODEL_VERSION)?;
        let count = reader.count()?;
        let nodes = reader.rows(
            count,
            16 + HIERARCHY_ROW_BYTES + 1 + size_of::<u32>(),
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
                })
            },
        )?;
        let count = reader.count()?;
        let clips = reader.rows(count, PRODUCT_BYTES, Reader::product)?;
        reader.finish()?;
        Ok(Self::with_animations(nodes, clips)?)
    }
}

fn header(magic: &[u8]) -> Vec<u8> {
    [magic, &VERSION.to_le_bytes()].concat()
}

fn reserve(bytes: &mut Vec<u8>, additional: usize) -> Result<(), CookedModelAssetError> {
    if additional > MAX_NPAK_ENTRY_BYTES - bytes.len() {
        return Err(CookedModelAssetError::TooLarge);
    }
    Ok(bytes.try_reserve(additional)?)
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
    let len =
        u16::try_from(name.len()).map_err(|_| CookedModelAssetError::NameTooLong(name.len()))?;
    reserve(bytes, HIERARCHY_ROW_BYTES + name.len())?;
    bytes.extend_from_slice(&parent.unwrap_or(NO_PARENT).to_le_bytes());
    write_floats(bytes, transform.to_cols_array());
    bytes.extend_from_slice(&len.to_le_bytes());
    bytes.extend_from_slice(name.as_bytes());
    Ok(())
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

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn open(bytes: &'a [u8], magic: &[u8]) -> Result<Self, CookedModelAssetError> {
        Self::open_version(bytes, magic, VERSION)
    }

    fn open_version(
        bytes: &'a [u8],
        magic: &[u8],
        expected: u16,
    ) -> Result<Self, CookedModelAssetError> {
        if bytes.len() > MAX_NPAK_ENTRY_BYTES {
            return Err(CookedModelAssetError::TooLarge);
        }
        let mut reader = Self(bytes);
        if reader.take(magic.len())? != magic {
            return Err(InvalidCooked("incorrect magic"));
        }
        let version = u16::from_le_bytes(reader.array()?);
        if version != expected {
            return Err(CookedModelAssetError::UnsupportedVersion(version));
        }
        Ok(reader)
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], CookedModelAssetError> {
        let (head, tail) = self
            .0
            .split_at_checked(count)
            .ok_or(InvalidCooked("truncated field"))?;
        self.0 = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], CookedModelAssetError> {
        let (array, tail) = self
            .0
            .split_first_chunk()
            .ok_or(InvalidCooked("truncated field"))?;
        self.0 = tail;
        Ok(*array)
    }

    fn count(&mut self) -> Result<usize, CookedModelAssetError> {
        usize::try_from(u32::from_le_bytes(self.array()?))
            .map_err(|_| CookedModelAssetError::TooLarge)
    }

    fn floats<const N: usize>(&mut self) -> Result<[f32; N], CookedModelAssetError> {
        let mut result = [0.0; N];
        for value in &mut result {
            *value = f32::from_le_bytes(self.array()?);
        }
        Ok(result)
    }

    fn boolean(&mut self) -> Result<bool, CookedModelAssetError> {
        match self.array()? {
            [0] => Ok(false),
            [1] => Ok(true),
            _ => Err(InvalidCooked("invalid boolean or presence tag")),
        }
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
        Ok(str::from_utf8(self.take(len)?)?.to_owned())
    }

    fn rows<T>(
        &mut self,
        count: usize,
        min_row_bytes: usize,
        mut read: impl FnMut(&mut Self) -> Result<T, CookedModelAssetError>,
    ) -> Result<Vec<T>, CookedModelAssetError> {
        if count > self.0.len() / min_row_bytes {
            return Err(InvalidCooked("record count exceeds remaining bytes"));
        }
        let mut rows = Vec::new();
        rows.try_reserve_exact(count)?;
        for _ in 0..count {
            rows.push(read(self)?);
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
