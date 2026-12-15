use nara_core::{Vec2, Vec3, Vec4};

use super::{
    CookedModelAssetError, InvalidCooked, Reader, check_expanded_rows, header, reserve,
    write_floats,
};
use crate::model::{
    Indices, MeshAsset, MeshAttributes, MeshAuxVertex, MeshMorphTarget, MeshTopology, MorphDelta3d,
    SubMeshRange, VertexSkin,
};

const MAGIC: &[u8; 4] = b"NMSH";
const VERSION: u16 = 1;
const ATTRIBUTE_BYTES: [usize; 7] = [12, 16, 8, 8, 16, 24, 40];
const VEC3_BYTES: usize = 3 * size_of::<f32>();
const SPARSE_DELTA_BYTES: usize = size_of::<u32>() + VEC3_BYTES;

impl MeshAsset {
    /// Encodes NMSH v1. The header holds the magic, `u16` version, `u16` stream flags,
    /// `u32` vertex and index counts, one-byte topology and index width, and `u32` submesh
    /// and morph target counts. Positions and indices are followed by the enabled streams
    /// in flag order, then submesh `(first_index, index_count)` pairs. A skin row contains
    /// four `u16` joints and four `f32` weights. Bit 6 enables auxiliary rows of eight
    /// `f32` lanes (geometric normal XYZ, thickness, bend, tip, phase, accumulation) and
    /// two `u32` lanes (cluster ID, part flags).
    ///
    /// One `f32` default weight per target follows the submeshes. Each target stores its
    /// position, normal, and tangent streams in order. A stream tag of 0 is absent, 1 is dense
    /// with one XYZ delta per vertex, and 2 is sparse with a `u32` count, packed `u32` indices,
    /// and the same number of XYZ deltas. Numeric values are little-endian. The mesh can
    /// contain up to 2^20 morph targets.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, CookedModelAssetError> {
        let attributes = self.attributes();
        let streams = [
            attributes.normals.is_some(),
            attributes.tangents.is_some(),
            attributes.tex_coords_0.is_some(),
            attributes.tex_coords_1.is_some(),
            attributes.colors.is_some(),
            attributes.skin.is_some(),
            self.aux().is_some(),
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
        let targets = self.morph_targets();
        check_expanded_rows(targets.len())?;
        let mut bytes = header(MAGIC, VERSION);
        let header_fields = size_of::<u16>() + 4 * size_of::<u32>() + 2;
        let base_len = payload_len(vertices, indices, index_width, submeshes.len(), streams)?;
        let morph_len = morph_payload_len(targets).ok_or(CookedModelAssetError::TooLarge)?;
        let remainder = base_len
            .checked_add(header_fields)
            .and_then(|len| len.checked_add(morph_len))
            .ok_or(CookedModelAssetError::TooLarge)?;
        reserve(&mut bytes, remainder)?;
        bytes.extend_from_slice(&flags.to_le_bytes());
        bytes.extend_from_slice(&(vertices as u32).to_le_bytes());
        bytes.extend_from_slice(&(indices as u32).to_le_bytes());
        bytes.extend_from_slice(&[self.topology() as u8, index_width as u8]);
        bytes.extend_from_slice(&submesh_count.to_le_bytes());
        bytes.extend_from_slice(&(targets.len() as u32).to_le_bytes());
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
        for aux in self.aux().into_iter().flatten() {
            write_floats(&mut bytes, aux.geo_normal);
            write_floats(
                &mut bytes,
                [
                    aux.thickness,
                    aux.wind_bend_weight,
                    aux.wind_tip_weight,
                    aux.wind_phase,
                    aux.accumulation_weight,
                ],
            );
            bytes.extend_from_slice(&aux.cluster_id.to_le_bytes());
            bytes.extend_from_slice(&aux.part_flags.to_le_bytes());
        }
        for range in submeshes {
            bytes.extend_from_slice(&range.first_index.to_le_bytes());
            bytes.extend_from_slice(&range.index_count.to_le_bytes());
        }
        for weight in self.default_morph_weights() {
            bytes.extend_from_slice(&weight.to_le_bytes());
        }
        for target in targets {
            for delta in [&target.positions, &target.normals, &target.tangents] {
                write_morph_delta(&mut bytes, delta.as_ref());
            }
        }
        Ok(bytes)
    }

    /// Decodes NMSH v1.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, CookedModelAssetError> {
        let mut reader = Reader::open_version(bytes, MAGIC, VERSION)?;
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
        let target_count = reader.count()?;
        Self::validate_counts(vertices, indices, topology)?;
        check_expanded_rows(target_count)?;
        let base_len = payload_len(vertices, indices, index_width, submeshes, streams)?;
        let mut base = Reader(nara_core::wire::ByteReader::new(reader.take(base_len)?));
        reader.check_rows(target_count, size_of::<f32>() + 3)?;
        let default_weights = reader.rows(target_count, size_of::<f32>(), Reader::float)?;
        let targets = reader.variable_rows(target_count, 3, |reader| {
            Ok(MeshMorphTarget {
                positions: read_morph_delta(reader, vertices)?,
                normals: read_morph_delta(reader, vertices)?,
                tangents: read_morph_delta(reader, vertices)?,
            })
        })?;
        reader.finish()?;

        let positions = base.rows(vertices, VEC3_BYTES, read_vec3)?;
        let indices = if index_width == 2 {
            Indices::U16(base.rows(indices, 2, |r| Ok(u16::from_le_bytes(r.array()?)))?)
        } else {
            Indices::U32(base.rows(indices, 4, |r| Ok(u32::from_le_bytes(r.array()?)))?)
        };
        let mut read = MeshStreamReader {
            reader: &mut base,
            streams,
            vertices,
        };
        let attributes = MeshAttributes {
            normals: read.stream(0, read_vec3)?,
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
        let aux = read.stream(6, |reader| {
            let geo_normal = reader.floats()?;
            let [
                thickness,
                wind_bend_weight,
                wind_tip_weight,
                wind_phase,
                accumulation_weight,
            ] = reader.floats()?;
            Ok(MeshAuxVertex {
                geo_normal,
                thickness,
                wind_bend_weight,
                wind_tip_weight,
                wind_phase,
                accumulation_weight,
                cluster_id: u32::from_le_bytes(reader.array()?),
                part_flags: u32::from_le_bytes(reader.array()?),
            })
        })?;
        let submeshes = base.rows(submeshes, 8, |r| {
            Ok(SubMeshRange {
                first_index: u32::from_le_bytes(r.array()?),
                index_count: u32::from_le_bytes(r.array()?),
            })
        })?;
        base.finish()?;
        Ok(
            Self::from_streams(positions, indices, attributes, topology, submeshes)?
                .with_aux(aux)?
                .with_morph_targets(targets, default_weights)?,
        )
    }
}

fn morph_payload_len(targets: &[MeshMorphTarget]) -> Option<usize> {
    let mut bytes = targets.len().checked_mul(size_of::<f32>() + 3)?;
    for target in targets {
        for stream in [&target.positions, &target.normals, &target.tangents]
            .into_iter()
            .flatten()
        {
            let len = match stream {
                MorphDelta3d::Dense(values) => values.len().checked_mul(VEC3_BYTES)?,
                MorphDelta3d::Sparse { indices, .. } => indices
                    .len()
                    .checked_mul(SPARSE_DELTA_BYTES)?
                    .checked_add(size_of::<u32>())?,
            };
            bytes = bytes.checked_add(len)?;
        }
    }
    Some(bytes)
}

fn write_morph_delta(bytes: &mut Vec<u8>, delta: Option<&MorphDelta3d>) {
    match delta {
        None => bytes.push(0),
        Some(MorphDelta3d::Dense(values)) => {
            bytes.push(1);
            write_stream(bytes, Some(values), |v| v.to_array());
        }
        Some(MorphDelta3d::Sparse { indices, values }) => {
            bytes.push(2);
            bytes.extend_from_slice(&(indices.len() as u32).to_le_bytes());
            for index in indices {
                bytes.extend_from_slice(&index.to_le_bytes());
            }
            write_stream(bytes, Some(values), |v| v.to_array());
        }
    }
}

fn read_morph_delta(
    reader: &mut Reader<'_>,
    vertices: usize,
) -> Result<Option<MorphDelta3d>, CookedModelAssetError> {
    match reader.array()? {
        [0] => Ok(None),
        [1] => Ok(Some(MorphDelta3d::Dense(
            reader.rows(vertices, VEC3_BYTES, read_vec3)?,
        ))),
        [2] => {
            let count = reader.count()?;
            if count > vertices {
                return Err(InvalidCooked("sparse morph count exceeds vertex count"));
            }
            reader.check_rows(count, SPARSE_DELTA_BYTES)?;
            let indices = reader.rows(count, size_of::<u32>(), |reader| {
                Ok(u32::from_le_bytes(reader.array()?))
            })?;
            let values = reader.rows(count, VEC3_BYTES, read_vec3)?;
            Ok(Some(MorphDelta3d::Sparse { indices, values }))
        }
        _ => Err(InvalidCooked("unknown morph delta stream tag")),
    }
}

fn read_vec3(reader: &mut Reader<'_>) -> Result<Vec3, CookedModelAssetError> {
    Ok(Vec3::from_array(reader.floats()?))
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
    streams: [bool; ATTRIBUTE_BYTES.len()],
) -> Result<usize, CookedModelAssetError> {
    let vertex_stride = VEC3_BYTES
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
    streams: [bool; ATTRIBUTE_BYTES.len()],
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
