use nara_asset::{AssetProductRef, NpakEntryKind};
use nara_core::Vec3;

use super::{ConvexHull3d, GeometryOptimizationError};

const HEADER: &[u8] = b"NCVX\x01\x00";

/// The NPAK kind used for the bounded, little-endian convex hull lists from VHACD.
#[must_use]
pub fn convex_collision_kind() -> NpakEntryKind {
    NpakEntryKind::custom("nara.collision.convex-hulls.v1").expect("valid collision kind ID")
}

/// Derives the collision product for a mesh imported with `geometry.vhacd`.
#[must_use]
pub fn convex_collision_product(mesh: AssetProductRef) -> AssetProductRef {
    AssetProductRef::named(mesh.source_id(), &format!("{mesh}:convex-collision"))
        .expect("nonempty collision product name")
}

pub(crate) fn encode_convex_hulls(hulls: &[ConvexHull3d]) -> Vec<u8> {
    let mut bytes = HEADER.to_vec();
    bytes.push(hulls.len() as u8);
    for hull in hulls {
        bytes.push(hull.vertices.len() as u8);
        for vertex in &hull.vertices {
            bytes.extend(vertex.to_array().into_iter().flat_map(f32::to_le_bytes));
        }
        bytes.extend(hull.indices.iter().map(|&index| index as u8));
    }
    bytes
}

/// Decodes an NCVX collision payload. Each hull stores a vertex count followed by XYZ floats and
/// `2 * (vertex_count - 2)` faces with three byte-sized indices each. Bounds and signed volume
/// are derived during validation.
pub fn decode_convex_hulls(
    mut bytes: &[u8],
) -> Result<Vec<ConvexHull3d>, GeometryOptimizationError> {
    fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], GeometryOptimizationError> {
        let (data, rest) = bytes
            .split_first_chunk()
            .ok_or(GeometryOptimizationError::InvalidHull)?;
        *bytes = rest;
        Ok(*data)
    }
    bytes = bytes
        .strip_prefix(HEADER)
        .ok_or(GeometryOptimizationError::InvalidHull)?;
    let [count] = take(&mut bytes)?;
    if count > 32 {
        return Err(GeometryOptimizationError::InvalidHull);
    }
    let mut hulls = Vec::with_capacity(count.into());
    for _ in 0..count {
        let [count] = take(&mut bytes)?;
        if !(4..=64).contains(&count) {
            return Err(GeometryOptimizationError::InvalidHull);
        }
        let mut vertices = Vec::with_capacity(count.into());
        for _ in 0..count {
            let (x, y, z) = (take(&mut bytes)?, take(&mut bytes)?, take(&mut bytes)?);
            vertices.push(Vec3::new(
                f32::from_le_bytes(x),
                f32::from_le_bytes(y),
                f32::from_le_bytes(z),
            ));
        }
        let (indices, remaining) = bytes
            .split_at_checked((usize::from(count) - 2) * 6)
            .ok_or(GeometryOptimizationError::InvalidHull)?;
        bytes = remaining;
        hulls.push(ConvexHull3d::new(
            vertices,
            indices.iter().copied().map(u32::from).collect(),
        )?);
    }
    if !bytes.is_empty() {
        return Err(GeometryOptimizationError::InvalidHull);
    }
    Ok(hulls)
}
