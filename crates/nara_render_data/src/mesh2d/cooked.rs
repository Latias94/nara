use nara_core::Vec2;

use super::{
    Mesh2dAsset, Mesh2dError, Mesh2dVertex, SkinWeight2d, SkinWeights, validate_counts,
    validate_geometry, validate_weights,
};

const MAGIC: &[u8; 4] = b"NMS2";
pub(super) const VERSION: u16 = 1;
const FLAG_SKINNED: u16 = 1;
const FLAG_FRINGE: u16 = 4;
const HEADER_BYTES: usize = 16;
const VERTEX_BYTES: usize = 32;
const WEIGHT_BYTES: usize = 24;

impl Mesh2dAsset {
    /// Writes NMS2 v1 as magic, `u16` version, `u16` flags, `u32` vertex and index counts,
    /// vertices (XY, UV, RGBA as eight `f32`s), and `u32` indices. When flags bit 0 is set,
    /// four `u16` joint indices and four `f32` weights per vertex follow the indices.
    /// Bit 2 appends one 0/1 fringe marker per vertex for feathered geometry.
    /// All numbers are little-endian.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, Mesh2dError> {
        let skin = self.skin_weights();
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(
            payload_len(self.vertices().len(), self.indices().len(), skin.is_some())
                + self.0.fringe.len(),
        )?;
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        let flags = if skin.is_some() {
            FLAG_SKINNED
        } else if !self.0.fringe.is_empty() {
            FLAG_FRINGE
        } else {
            0
        };
        bytes.extend_from_slice(&flags.to_le_bytes());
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
        if let Some(skin) = skin {
            for weight in skin {
                for joint in weight.joints {
                    bytes.extend_from_slice(&joint.to_le_bytes());
                }
                for value in weight.weights {
                    bytes.extend_from_slice(&value.to_le_bytes());
                }
            }
        }
        bytes.extend_from_slice(&self.0.fringe);
        Ok(bytes)
    }

    /// Validates and loads an NMS2 v1 payload.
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
        let flags = u16::from_le_bytes([header[6], header[7]]);
        if !matches!(flags, 0 | FLAG_SKINNED | FLAG_FRINGE) {
            return Err(Mesh2dError::InvalidCooked("unsupported mesh flags"));
        }
        let skinned = flags & FLAG_SKINNED != 0;
        let [vertex_count, index_count] = std::array::from_fn(|index| {
            let offset = 8 + index * 4;
            u32::from_le_bytes(
                header[offset..offset + 4]
                    .try_into()
                    .expect("fixed NMS2 count"),
            ) as usize
        });
        validate_counts(vertex_count, index_count)?;
        let markers = usize::from(flags == FLAG_FRINGE) * vertex_count;
        if bytes.len() != payload_len(vertex_count, index_count, skinned) + markers {
            return Err(Mesh2dError::InvalidCooked("incorrect mesh data length"));
        }
        let (body, fringe) = body.split_at(body.len() - markers);
        if markers > 0
            && (fringe.iter().any(|&flag| flag > 1) || !fringe.contains(&0) || !fringe.contains(&1))
        {
            return Err(Mesh2dError::InvalidCooked("invalid fringe markers"));
        }
        let (vertices, rest) = body.split_at(vertex_count * VERTEX_BYTES);
        let (indices, weights) = rest.split_at(index_count * size_of::<u32>());
        let vertices = vertices.as_chunks::<VERTEX_BYTES>().0;
        let indices = indices.as_chunks::<4>().0;
        let weights = weights.as_chunks::<WEIGHT_BYTES>().0;
        let bounds = validate_geometry(
            vertices.iter().map(decode_vertex),
            indices.iter().copied().map(u32::from_le_bytes),
            vertex_count,
        )?;
        let skin = if skinned {
            let joints = validate_weights(weights.iter().map(decode_weight))?;
            let mut decoded_weights = Vec::new();
            decoded_weights.try_reserve_exact(vertex_count)?;
            decoded_weights.extend(weights.iter().map(decode_weight));
            Some(SkinWeights {
                vertices: decoded_weights,
                joints,
            })
        } else {
            None
        };
        let mut decoded_vertices = Vec::new();
        decoded_vertices.try_reserve_exact(vertex_count)?;
        decoded_vertices.extend(vertices.iter().map(decode_vertex));
        let mut decoded_indices = Vec::new();
        decoded_indices.try_reserve_exact(index_count)?;
        decoded_indices.extend(indices.iter().copied().map(u32::from_le_bytes));
        Self::from_validated(decoded_vertices, decoded_indices, bounds, skin)
            .with_fringe(fringe.to_vec())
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

fn decode_weight(weight: &[u8; WEIGHT_BYTES]) -> SkinWeight2d {
    let (joints, weights) = weight.split_at(8);
    let joints = joints.as_chunks::<2>().0;
    let weights = weights.as_chunks::<4>().0;
    SkinWeight2d {
        joints: std::array::from_fn(|i| u16::from_le_bytes(joints[i])),
        weights: std::array::from_fn(|i| f32::from_le_bytes(weights[i])),
    }
}

fn payload_len(vertices: usize, indices: usize, skinned: bool) -> usize {
    let geometry = vertices * VERTEX_BYTES + indices * size_of::<u32>();
    let weights = usize::from(skinned) * vertices * WEIGHT_BYTES;
    HEADER_BYTES + geometry + weights
}
