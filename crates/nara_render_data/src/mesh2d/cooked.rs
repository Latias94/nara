use nara_core::Vec2;

use super::{Mesh2dAsset, Mesh2dError, Mesh2dVertex, validate_counts, validate_geometry};

const MAGIC: &[u8; 4] = b"NMS2";
pub(super) const VERSION: u16 = 1;
const HEADER_BYTES: usize = 14;
const VERTEX_BYTES: usize = 32;

impl Mesh2dAsset {
    /// Writes NMS2 v1 as magic, `u16` version, `u32` vertex and index counts, vertices
    /// (XY, UV, RGBA as eight `f32`s), and `u32` indices. All numbers are little-endian.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, Mesh2dError> {
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(payload_len(self.vertices().len(), self.indices().len()))?;
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(&(self.vertices().len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(self.indices().len() as u32).to_le_bytes());
        for vertex in self.vertices() {
            for value in vertex
                .position
                .to_array()
                .into_iter()
                .chain(vertex.uv.to_array())
                .chain(vertex.color)
            {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
        }
        for index in self.indices() {
            bytes.extend_from_slice(&index.to_le_bytes());
        }
        Ok(bytes)
    }

    pub fn from_cooked(bytes: &[u8]) -> Result<Self, Mesh2dError> {
        let (header, body) = bytes
            .split_first_chunk::<HEADER_BYTES>()
            .ok_or(Mesh2dError::InvalidCooked("truncated header"))?;
        if &header[..4] != MAGIC {
            return Err(Mesh2dError::InvalidCooked("incorrect magic"));
        }
        let version = u16::from_le_bytes([header[4], header[5]]);
        if version != VERSION {
            return Err(Mesh2dError::UnsupportedVersion(version));
        }
        let [vertex_count, index_count] = std::array::from_fn(|index| {
            let offset = 6 + index * 4;
            u32::from_le_bytes(
                header[offset..offset + 4]
                    .try_into()
                    .expect("fixed NMS2 count"),
            ) as usize
        });
        validate_counts(vertex_count, index_count)?;
        if bytes.len() != payload_len(vertex_count, index_count) {
            return Err(Mesh2dError::InvalidCooked("incorrect mesh data length"));
        }
        let (vertices, indices) = body.split_at(vertex_count * VERTEX_BYTES);
        let vertices = vertices.as_chunks::<VERTEX_BYTES>().0;
        let indices = indices.as_chunks::<4>().0;
        let bounds = validate_geometry(
            vertices.iter().map(decode_vertex),
            indices.iter().copied().map(u32::from_le_bytes),
            vertex_count,
        )?;
        let mut decoded_vertices = Vec::new();
        decoded_vertices.try_reserve_exact(vertex_count)?;
        decoded_vertices.extend(vertices.iter().map(decode_vertex));
        let mut decoded_indices = Vec::new();
        decoded_indices.try_reserve_exact(index_count)?;
        decoded_indices.extend(indices.iter().copied().map(u32::from_le_bytes));
        Ok(Self::from_validated(
            decoded_vertices,
            decoded_indices,
            bounds,
        ))
    }
}

fn decode_vertex(vertex: &[u8; VERTEX_BYTES]) -> Mesh2dVertex {
    let [x, y, u, v, r, g, b, a] = std::array::from_fn(|index| {
        let offset = index * 4;
        f32::from_le_bytes(
            vertex[offset..offset + 4]
                .try_into()
                .expect("fixed NMS2 vertex field"),
        )
    });
    Mesh2dVertex {
        position: Vec2::new(x, y),
        uv: Vec2::new(u, v),
        color: [r, g, b, a],
    }
}

fn payload_len(vertices: usize, indices: usize) -> usize {
    HEADER_BYTES + vertices * VERTEX_BYTES + indices * size_of::<u32>()
}
