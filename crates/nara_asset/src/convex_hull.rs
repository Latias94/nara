//! Cooked convex collision pieces in local mesh space.

use std::collections::{BTreeMap, HashSet};

use nara_core::{Aabb3d, Vec3};

use crate::{AssetProductRef, NpakEntryKind};

const HEADER: &[u8] = b"NCVX\x01\x00";
const MAX_HULLS: usize = 32;
const MAX_VERTICES: usize = 64;

/// NPAK tag for NCVX v1 products.
#[must_use]
pub fn convex_collision_kind() -> NpakEntryKind {
    NpakEntryKind::custom("nara.collision.convex-hulls.v1").expect("valid collision kind ID")
}

/// Derives the NCVX reference from a logical mesh's first primitive product.
#[must_use]
pub fn convex_collision_product(first_mesh: AssetProductRef) -> AssetProductRef {
    AssetProductRef::named(
        first_mesh.source_id(),
        &format!("{first_mesh}:convex-collision"),
    )
    .expect("nonempty collision product name")
}

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum ConvexHullError {
    #[error("invalid NCVX v1 convex hull set encoding")]
    InvalidEncoding,
    #[error("an NCVX convex hull set may contain at most {MAX_HULLS} hulls")]
    TooManyHulls,
    #[error(
        "NCVX hull must be a connected, outward-wound convex triangle manifold with 4 to {MAX_VERTICES} distinct vertices"
    )]
    InvalidHull,
}

/// A closed, outward-wound convex triangle mesh in local coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct ConvexHull3d {
    pub vertices: Vec<Vec3>,
    pub indices: Vec<u32>,
    pub bounds: Aabb3d,
    pub volume: f32,
}

impl ConvexHull3d {
    pub fn new(vertices: Vec<Vec3>, indices: Vec<u32>) -> Result<Self, ConvexHullError> {
        let (bounds, volume) = validate(&vertices, &indices).ok_or(ConvexHullError::InvalidHull)?;
        Ok(Self {
            vertices,
            indices,
            bounds,
            volume,
        })
    }

    #[must_use]
    pub fn is_convex(&self) -> bool {
        validate(&self.vertices, &self.indices).is_some()
    }
}

/// Validated cooked collision hulls for a logical mesh.
#[derive(Debug, Clone, PartialEq)]
pub struct ConvexHullSetAsset(Vec<ConvexHull3d>);

impl ConvexHullSetAsset {
    pub fn new(mut hulls: Vec<ConvexHull3d>) -> Result<Self, ConvexHullError> {
        if hulls.len() > MAX_HULLS {
            return Err(ConvexHullError::TooManyHulls);
        }
        for hull in &mut hulls {
            (hull.bounds, hull.volume) =
                validate(&hull.vertices, &hull.indices).ok_or(ConvexHullError::InvalidHull)?;
        }
        Ok(Self(hulls))
    }

    #[must_use]
    pub fn hulls(&self) -> &[ConvexHull3d] {
        &self.0
    }

    /// After the magic and little-endian `u16` version comes the `u8` hull count. Each hull has
    /// a `u8` vertex count, little-endian XYZ floats, and `2 * (vertex_count - 2)` triangles
    /// of three `u8` indices each.
    #[must_use]
    pub fn encode_cooked(&self) -> Vec<u8> {
        let mut bytes = HEADER.to_vec();
        bytes.push(self.0.len() as u8);
        for hull in &self.0 {
            bytes.push(hull.vertices.len() as u8);
            for vertex in &hull.vertices {
                bytes.extend(vertex.to_array().into_iter().flat_map(f32::to_le_bytes));
            }
            bytes.extend(hull.indices.iter().map(|&index| index as u8));
        }
        bytes
    }

    pub fn from_cooked(bytes: &[u8]) -> Result<Self, ConvexHullError> {
        decode_convex_hulls(bytes).map(Self)
    }
}

/// Decodes the ordered local-space hulls in an NCVX v1 product.
pub fn decode_convex_hulls(mut bytes: &[u8]) -> Result<Vec<ConvexHull3d>, ConvexHullError> {
    fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], ConvexHullError> {
        let (data, rest) = bytes
            .split_first_chunk()
            .ok_or(ConvexHullError::InvalidEncoding)?;
        *bytes = rest;
        Ok(*data)
    }

    bytes = bytes
        .strip_prefix(HEADER)
        .ok_or(ConvexHullError::InvalidEncoding)?;
    let [count] = take(&mut bytes)?;
    let count = usize::from(count);
    const MIN_HULL_BYTES: usize = 1 + 4 * 12 + (4 - 2) * 6;
    if count > MAX_HULLS {
        return Err(ConvexHullError::TooManyHulls);
    }
    if count > bytes.len() / MIN_HULL_BYTES {
        return Err(ConvexHullError::InvalidEncoding);
    }
    let mut hulls = Vec::new();
    hulls
        .try_reserve_exact(count)
        .map_err(|_| ConvexHullError::InvalidEncoding)?;
    for _ in 0..count {
        let [count] = take(&mut bytes)?;
        let count = usize::from(count);
        if !(4..=MAX_VERTICES).contains(&count) {
            return Err(ConvexHullError::InvalidHull);
        }
        if count * 12 + (count - 2) * 6 > bytes.len() {
            return Err(ConvexHullError::InvalidEncoding);
        }
        let mut vertices = Vec::new();
        vertices
            .try_reserve_exact(count)
            .map_err(|_| ConvexHullError::InvalidEncoding)?;
        for _ in 0..count {
            vertices.push(Vec3::new(
                f32::from_le_bytes(take(&mut bytes)?),
                f32::from_le_bytes(take(&mut bytes)?),
                f32::from_le_bytes(take(&mut bytes)?),
            ));
        }
        let (indices, remaining) = bytes
            .split_at_checked((count - 2) * 6)
            .ok_or(ConvexHullError::InvalidEncoding)?;
        bytes = remaining;
        let mut decoded_indices = Vec::new();
        decoded_indices
            .try_reserve_exact(indices.len())
            .map_err(|_| ConvexHullError::InvalidEncoding)?;
        decoded_indices.extend(indices.iter().copied().map(u32::from));
        hulls.push(ConvexHull3d::new(vertices, decoded_indices)?);
    }
    if !bytes.is_empty() {
        return Err(ConvexHullError::InvalidEncoding);
    }
    Ok(hulls)
}

fn validate(vertices: &[Vec3], indices: &[u32]) -> Option<(Aabb3d, f32)> {
    if !(4..=MAX_VERTICES).contains(&vertices.len()) || indices.len() != (vertices.len() - 2) * 6 {
        return None;
    }
    let mut unique = HashSet::with_capacity(vertices.len());
    let mut min = Vec3::splat(f32::INFINITY);
    let mut max = Vec3::splat(f32::NEG_INFINITY);
    for &point in vertices {
        let key = point
            .to_array()
            .map(|value| if value == 0.0 { 0 } else { value.to_bits() });
        if !point.is_finite() || !unique.insert(key) {
            return None;
        }
        min = min.min(point);
        max = max.max(point);
    }
    let bounds = Aabb3d::new(min, max)?;
    let min = min.as_dvec3();
    let max = max.as_dvec3();
    let extent = (max - min).max_element();
    let center = min.midpoint(max);
    let points: Vec<_> = vertices
        .iter()
        .map(|point| (point.as_dvec3() - center) / extent)
        .collect();
    let mut edges = BTreeMap::new();
    let mut volume = 0.0;
    for &[a, b, c] in indices.as_chunks::<3>().0 {
        let (pa, pb, pc) = (
            *points.get(a as usize)?,
            *points.get(b as usize)?,
            *points.get(c as usize)?,
        );
        let normal = (pb - pa).cross(pc - pa).try_normalize()?;
        if points.iter().any(|&point| normal.dot(point - pa) > 1.0e-5) {
            return None;
        }
        for (from, to, next) in [(a, b, c), (b, c, a), (c, a, b)] {
            if edges.insert((from, to), next).is_some() {
                return None;
            }
        }
        volume += pa.dot(pb.cross(pc));
    }
    let volume = (volume * extent.powi(3) / 6.0) as f32;
    (volume.is_finite() && volume > 0.0 && single_shell(vertices.len(), &edges))
        .then_some((bounds, volume))
}

fn single_shell(count: usize, edges: &BTreeMap<(u32, u32), u32>) -> bool {
    let mut reachable = 1_u64;
    let mut pending = vec![0];
    for vertex in 0..count as u32 {
        let mut corners = edges.range((vertex, 0)..=(vertex, u32::MAX));
        let Some((&(_, first), &next)) = corners.next() else {
            return false;
        };
        // A vertex fan must visit every incident face before returning to the starting edge.
        let mut next = next;
        for _ in corners {
            if next == first {
                return false;
            }
            let Some(&corner) = edges.get(&(vertex, next)) else {
                return false;
            };
            next = corner;
        }
        if next != first {
            return false;
        }
    }
    while let Some(vertex) = pending.pop() {
        for (&(_, other), _) in edges.range((vertex, 0)..=(vertex, u32::MAX)) {
            let mask = 1_u64 << other;
            if reachable & mask == 0 {
                reachable |= mask;
                pending.push(other);
            }
        }
    }
    reachable.count_ones() as usize == count
}

/// Loads a validated NCVX product for use by physics or application code.
#[derive(Clone, Copy, Debug, Default)]
pub struct ConvexHullSetLoader;

#[cfg(feature = "runtime")]
impl crate::AssetLoader for ConvexHullSetLoader {
    type Asset = ConvexHullSetAsset;
    type Error = ConvexHullError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(convex_collision_kind())
    }

    fn load(
        &self,
        bytes: &[u8],
        _: &mut crate::AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        ConvexHullSetAsset::from_cooked(bytes)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}
