use nara_core::{Vec2, Vec3, Vec4};

use super::{CookedModelAssetError, InvalidCooked, Reader, header, reserve, write_floats};
use crate::model::{Indices, MeshAsset, MeshAttributes, MeshTopology, SubMeshRange, VertexSkin};

const MAGIC: &[u8] = b"NMSH";
const ATTRIBUTE_BYTES: [usize; 6] = [12, 16, 8, 8, 16, 24];

impl MeshAsset {
    /// Encodes NMSH v1. The header holds the magic, `u16` version, `u16` stream flags,
    /// `u32` vertex count, `u32` index count, one-byte topology and index width, and a `u32`
    /// submesh count. Positions and indices are followed by the enabled vertex streams in flag
    /// order, then submesh `(first_index, index_count)` pairs. Numeric values are little-endian.
    /// A skin row contains four `u16` joints and four `f32` weights.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, CookedModelAssetError> {
        let attributes = self.attributes();
        let streams = [
            attributes.normals.is_some(),
            attributes.tangents.is_some(),
            attributes.tex_coords_0.is_some(),
            attributes.tex_coords_1.is_some(),
            attributes.colors.is_some(),
            attributes.skin.is_some(),
        ];
        let flags = streams
            .iter()
            .enumerate()
            .fold(0, |flags, (bit, &present)| {
                flags | (u16::from(present) << bit)
            });
        let vertices = self.positions().len();
        let indices = self.indices().len();
        let index_width = match self.indices() {
            Indices::U16(_) => 2,
            Indices::U32(_) => 4,
        };
        let submeshes = self.submeshes();
        let submesh_count =
            u32::try_from(submeshes.len()).map_err(|_| CookedModelAssetError::TooLarge)?;
        let mut bytes = header(MAGIC);
        let header_fields = size_of::<u16>() + 3 * size_of::<u32>() + 2;
        let bytes_after_header =
            payload_len(vertices, indices, index_width, submeshes.len(), streams)?
                .checked_add(header_fields)
                .ok_or(CookedModelAssetError::TooLarge)?;
        reserve(&mut bytes, bytes_after_header)?;
        bytes.extend_from_slice(&flags.to_le_bytes());
        bytes.extend_from_slice(&(vertices as u32).to_le_bytes());
        bytes.extend_from_slice(&(indices as u32).to_le_bytes());
        bytes.extend_from_slice(&[self.topology() as u8, index_width as u8]);
        bytes.extend_from_slice(&submesh_count.to_le_bytes());
        for position in self.positions() {
            write_floats(&mut bytes, position.to_array());
        }
        match self.indices() {
            Indices::U16(indices) => {
                for index in indices {
                    bytes.extend_from_slice(&index.to_le_bytes());
                }
            }
            Indices::U32(indices) => {
                for index in indices {
                    bytes.extend_from_slice(&index.to_le_bytes());
                }
            }
        }
        write_stream(&mut bytes, attributes.normals.as_deref(), |v| v.to_array());
        write_stream(&mut bytes, attributes.tangents.as_deref(), |v| v.to_array());
        write_stream(&mut bytes, attributes.tex_coords_0.as_deref(), |v| {
            v.to_array()
        });
        write_stream(&mut bytes, attributes.tex_coords_1.as_deref(), |v| {
            v.to_array()
        });
        write_stream(&mut bytes, attributes.colors.as_deref(), |v| v.to_array());
        for skin in attributes.skin.as_deref().into_iter().flatten() {
            for joint in skin.joints {
                bytes.extend_from_slice(&joint.to_le_bytes());
            }
            write_floats(&mut bytes, skin.weights);
        }
        for range in submeshes {
            bytes.extend_from_slice(&range.first_index.to_le_bytes());
            bytes.extend_from_slice(&range.index_count.to_le_bytes());
        }
        Ok(bytes)
    }

    /// Checks the payload extent before allocating streams, then validates the mesh.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, CookedModelAssetError> {
        let mut reader = Reader::open(bytes, MAGIC)?;
        let flags = u16::from_le_bytes(reader.array()?);
        if flags >> ATTRIBUTE_BYTES.len() != 0 {
            return Err(InvalidCooked("unknown mesh stream flags"));
        }
        let streams = std::array::from_fn(|bit| flags & (1 << bit) != 0);
        let vertices = reader.count()?;
        let indices = reader.count()?;
        let [topology, index_width] = reader.array()?;
        let topology = match topology {
            0 => MeshTopology::TriangleList,
            1 => MeshTopology::LineList,
            2 => MeshTopology::PointList,
            _ => return Err(InvalidCooked("unknown mesh topology")),
        };
        let index_width = usize::from(index_width);
        if !matches!(index_width, 2 | 4) {
            return Err(InvalidCooked("unknown mesh index width"));
        }
        let submeshes = reader.count()?;
        if reader.0.len() != payload_len(vertices, indices, index_width, submeshes, streams)? {
            return Err(InvalidCooked("incorrect mesh payload length"));
        }
        let positions = reader.rows(vertices, 12, |r| Ok(Vec3::from_array(r.floats()?)))?;
        let indices = if index_width == 2 {
            Indices::U16(reader.rows(indices, 2, |r| Ok(u16::from_le_bytes(r.array()?)))?)
        } else {
            Indices::U32(reader.rows(indices, 4, |r| Ok(u32::from_le_bytes(r.array()?)))?)
        };
        let mut read = MeshStreamReader {
            reader: &mut reader,
            streams,
            vertices,
        };
        let attributes = MeshAttributes {
            normals: read.stream(0, |r| Ok(Vec3::from_array(r.floats()?)))?,
            tangents: read.stream(1, |r| Ok(Vec4::from_array(r.floats()?)))?,
            tex_coords_0: read.stream(2, |r| Ok(Vec2::from_array(r.floats()?)))?,
            tex_coords_1: read.stream(3, |r| Ok(Vec2::from_array(r.floats()?)))?,
            colors: read.stream(4, |r| Ok(Vec4::from_array(r.floats()?)))?,
            skin: read.stream(5, |r| {
                let joints = r.array::<8>()?;
                let (joints, _) = joints.as_chunks::<2>();
                Ok(VertexSkin {
                    joints: std::array::from_fn(|lane| u16::from_le_bytes(joints[lane])),
                    weights: r.floats()?,
                })
            })?,
        };
        let submeshes = reader.rows(submeshes, 8, |r| {
            Ok(SubMeshRange {
                first_index: u32::from_le_bytes(r.array()?),
                index_count: u32::from_le_bytes(r.array()?),
            })
        })?;
        reader.finish()?;
        Ok(Self::from_streams(
            positions, indices, attributes, topology, submeshes,
        )?)
    }
}

fn write_stream<T, const N: usize>(
    bytes: &mut Vec<u8>,
    stream: Option<&[T]>,
    components: impl Fn(&T) -> [f32; N],
) {
    for value in stream.into_iter().flatten() {
        write_floats(bytes, components(value));
    }
}

fn payload_len(
    vertices: usize,
    indices: usize,
    index_width: usize,
    submeshes: usize,
    streams: [bool; 6],
) -> Result<usize, CookedModelAssetError> {
    let vertex_stride = 12
        + ATTRIBUTE_BYTES
            .into_iter()
            .zip(streams)
            .filter_map(|(bytes, present)| present.then_some(bytes))
            .sum::<usize>();
    vertices
        .checked_mul(vertex_stride)
        .and_then(|bytes| bytes.checked_add(indices.checked_mul(index_width)?))
        .and_then(|bytes| bytes.checked_add(submeshes.checked_mul(8)?))
        .ok_or(CookedModelAssetError::TooLarge)
}

struct MeshStreamReader<'r, 'a> {
    reader: &'r mut Reader<'a>,
    streams: [bool; 6],
    vertices: usize,
}

impl<'a> MeshStreamReader<'_, 'a> {
    fn stream<T>(
        &mut self,
        index: usize,
        read: impl FnMut(&mut Reader<'a>) -> Result<T, CookedModelAssetError>,
    ) -> Result<Option<Vec<T>>, CookedModelAssetError> {
        self.streams[index]
            .then(|| {
                self.reader
                    .rows(self.vertices, ATTRIBUTE_BYTES[index], read)
            })
            .transpose()
    }
}
