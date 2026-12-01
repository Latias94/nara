use std::{collections::BTreeMap, sync::Arc};

use nara_core::Vec3;

const MAGIC: &[u8; 4] = b"NNAV";
const VERSION: u32 = 1;
const HEADER_BYTES: usize = 16;
const ROW_BYTES: usize = 12;
const MAX_ROWS: usize = 1 << 18;
const MAX_COORDINATE: f32 = 1e8;

/// A walkable triangle surface in scene units. Full XYZ vertex identity keeps overlapping
/// floors separate. Triangles sharing an edge in XYZ share a navigation portal.
#[derive(Clone, Debug, PartialEq)]
pub struct NavMeshAsset {
    vertices: Arc<[Vec3]>,
    triangles: Arc<[[u32; 3]]>,
    edges: Arc<[NavEdge]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NavEdge {
    vertices: [u32; 2],
    portal: bool,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NavMeshError {
    #[error("invalid NNAV header or payload length")]
    InvalidCooked,
    #[error("unsupported NNAV version {0}")]
    UnsupportedVersion(u32),
    #[error("navigation needs 3..={MAX_ROWS} vertices and 1..={MAX_ROWS} triangles")]
    InvalidCount,
    #[error("navigation vertex {0} is non-finite or exceeds the coordinate limit")]
    InvalidVertex(usize),
    #[error("navigation triangle {0} has an invalid index or no area in XZ")]
    InvalidTriangle(usize),
    #[error("navigation edge {0:?} is used by overlapping or non-manifold faces")]
    InvalidEdge([u32; 2]),
}

impl NavMeshAsset {
    /// Validates a walkable triangle mesh. Winding is normalized to counterclockwise in XZ.
    /// Use the same vertex indices on both sides of a traversable edge.
    pub fn new(
        mut vertices: Vec<Vec3>,
        mut triangles: Vec<[u32; 3]>,
    ) -> Result<Self, NavMeshError> {
        validate_counts(vertices.len(), triangles.len())?;
        for (index, vertex) in vertices.iter_mut().enumerate() {
            if !vertex.is_finite() || vertex.abs().max_element() > MAX_COORDINATE {
                return Err(NavMeshError::InvalidVertex(index));
            }
            *vertex = vertex.map(|v| if v == 0.0 { 0.0 } else { v });
        }
        let mut edges = BTreeMap::new();
        for (index, triangle) in triangles.iter_mut().enumerate() {
            let [Some(&a), Some(&b), Some(&c)] = triangle.map(|i| vertices.get(i as usize)) else {
                return Err(NavMeshError::InvalidTriangle(index));
            };
            let area = (b.as_dvec3() - a.as_dvec3())
                .cross(c.as_dvec3() - a.as_dvec3())
                .y;
            if area.abs() <= f64::from(f32::MIN_POSITIVE) {
                return Err(NavMeshError::InvalidTriangle(index));
            }
            if area > 0.0 {
                triangle.swap(1, 2);
            }
            let [a, b, c] = *triangle;
            for [a, b] in [[a, b], [b, c], [c, a]] {
                let key = [a.min(b), a.max(b)];
                let direction = if a < b { 1 } else { 2 };
                let edge = edges.entry(key).or_insert(0);
                if *edge & direction != 0 {
                    return Err(NavMeshError::InvalidEdge(key));
                }
                *edge |= direction;
            }
        }
        Ok(Self {
            vertices: vertices.into(),
            triangles: triangles.into(),
            edges: edges
                .into_iter()
                .map(|(vertices, use_bits)| NavEdge {
                    vertices,
                    portal: use_bits == 3,
                })
                .collect(),
        })
    }

    #[must_use]
    pub fn vertices(&self) -> &[Vec3] {
        &self.vertices
    }

    #[must_use]
    pub fn triangles(&self) -> &[[u32; 3]] {
        &self.triangles
    }

    /// Walkable edges for visualization. The flag identifies an edge shared by two polygons.
    pub fn edges(&self) -> impl ExactSizeIterator<Item = ([Vec3; 2], bool)> + '_ {
        self.edges.iter().map(|edge| {
            (
                edge.vertices.map(|vertex| self.vertices[vertex as usize]),
                edge.portal,
            )
        })
    }

    /// Encodes NNAV v1. The magic is followed by the version, vertex count and triangle count.
    /// Each vertex is three f32 coordinates, and each triangle is three u32 vertex indices.
    /// All scalar fields use little endian.
    #[must_use]
    pub fn encode_cooked(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(
            HEADER_BYTES + ROW_BYTES * (self.vertices.len() + self.triangles.len()),
        );
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(&(self.vertices.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(self.triangles.len() as u32).to_le_bytes());
        for vertex in self.vertices.iter() {
            for coordinate in vertex.to_array() {
                bytes.extend_from_slice(&coordinate.to_le_bytes());
            }
        }
        for triangle in self.triangles.iter() {
            for index in triangle {
                bytes.extend_from_slice(&index.to_le_bytes());
            }
        }
        bytes
    }

    /// Decodes one complete NNAV v1 product. Counts and payload length are checked before allocation.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, NavMeshError> {
        let (header, payload) = bytes
            .split_at_checked(HEADER_BYTES)
            .ok_or(NavMeshError::InvalidCooked)?;
        if &header[..4] != MAGIC {
            return Err(NavMeshError::InvalidCooked);
        }
        let (header, []) = header[4..].as_chunks::<4>() else {
            return Err(NavMeshError::InvalidCooked);
        };
        let [version, vertices, triangles] =
            [header[0], header[1], header[2]].map(u32::from_le_bytes);
        if version != VERSION {
            return Err(NavMeshError::UnsupportedVersion(version));
        }
        let (vertices, triangles) = (vertices as usize, triangles as usize);
        validate_counts(vertices, triangles)?;
        if payload.len() != (vertices + triangles) * ROW_BYTES {
            return Err(NavMeshError::InvalidCooked);
        }
        let (rows, _) = payload.as_chunks::<4>();
        let (vertices, triangles) = rows.split_at(vertices * 3);
        let (vertices, _) = vertices.as_chunks::<3>();
        let (triangles, _) = triangles.as_chunks::<3>();
        Self::new(
            vertices
                .iter()
                .map(|row| Vec3::from_array(row.map(f32::from_le_bytes)))
                .collect(),
            triangles
                .iter()
                .map(|row| row.map(u32::from_le_bytes))
                .collect(),
        )
    }
}

fn validate_counts(vertices: usize, triangles: usize) -> Result<(), NavMeshError> {
    if !(3..=MAX_ROWS).contains(&vertices) || !(1..=MAX_ROWS).contains(&triangles) {
        return Err(NavMeshError::InvalidCount);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_zero_has_one_encoding_and_subnormal_xz_area_is_rejected() {
        let make = |a, b| NavMeshAsset::new(vec![a, b, Vec3::Z], vec![[0, 1, 2]]);
        assert_eq!(
            make(-Vec3::ZERO, Vec3::X).unwrap().encode_cooked(),
            make(Vec3::ZERO, Vec3::X).unwrap().encode_cooked()
        );
        for width in [f32::from_bits(1), f32::MIN_POSITIVE] {
            assert!(matches!(
                make(Vec3::ZERO, Vec3::X * width),
                Err(NavMeshError::InvalidTriangle(0))
            ));
        }
    }

    #[test]
    fn wire_roundtrip_and_rejects_bad_shape_before_query_construction() {
        let mesh = NavMeshAsset::new(vec![Vec3::ZERO, Vec3::X, Vec3::Z], vec![[0, 1, 2]]).unwrap();
        let mut wire = mesh.encode_cooked();
        assert_eq!(NavMeshAsset::from_cooked(&wire).unwrap(), mesh);
        assert!(matches!(
            NavMeshAsset::from_cooked(&wire[..wire.len() - 1]),
            Err(NavMeshError::InvalidCooked)
        ));
        wire[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            NavMeshAsset::from_cooked(&wire),
            Err(NavMeshError::InvalidCount)
        ));
        assert!(matches!(
            NavMeshAsset::new(mesh.vertices().into(), vec![[0, 1, 3]]),
            Err(NavMeshError::InvalidTriangle(0))
        ));
        assert!(matches!(
            NavMeshAsset::new(mesh.vertices().into(), vec![[0, 1, 2], [0, 2, 1]]),
            Err(NavMeshError::InvalidEdge(_))
        ));
    }
}
