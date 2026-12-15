use nara_core::{Aabb3d, Vec2, Vec3, Vec4};

use super::{SkeletonAsset, in_unit_interval};

/// Dense mesh vertex indices in the source's chosen width.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Indices {
    U16(Vec<u16>),
    U32(Vec<u32>),
}

impl Indices {
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::U16(indices) => indices.len(),
            Self::U32(indices) => indices.len(),
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        let (short, wide): (&[u16], &[u32]) = match self {
            Self::U16(indices) => (indices, &[]),
            Self::U32(indices) => (&[], indices),
        };
        short
            .iter()
            .map(|&index| u32::from(index))
            .chain(wide.iter().copied())
    }
}

/// Primitive assembly for the index stream and its submeshes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MeshTopology {
    #[default]
    TriangleList,
    LineList,
    PointList,
}

impl MeshTopology {
    const fn stride(self) -> u32 {
        match self {
            Self::TriangleList => 3,
            Self::LineList => 2,
            Self::PointList => 1,
        }
    }
}

/// A nonempty index interval, aligned to the topology's primitive size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubMeshRange {
    pub first_index: u32,
    pub index_count: u32,
}

/// Four influences into the joint palette of the skeleton used to draw a vertex.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VertexSkin {
    pub joints: [u16; 4],
    pub weights: [f32; 4],
}

/// Optional per-vertex streams. An enabled stream contains one value per position.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct MeshAttributes {
    /// Unit normals.
    pub normals: Option<Vec<Vec3>>,
    /// Unit XYZ tangent and a W handedness of -1 or +1.
    pub tangents: Option<Vec<Vec4>>,
    pub tex_coords_0: Option<Vec<Vec2>>,
    pub tex_coords_1: Option<Vec<Vec2>>,
    /// Linear RGBA values in the unit interval.
    pub colors: Option<Vec<Vec4>>,
    pub skin: Option<Vec<VertexSkin>>,
}

/// One optional auxiliary vertex, independent of the texture coordinates and skin palette.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MeshAuxVertex {
    /// Unit geometric normal retained when the shading normal is overridden.
    pub geo_normal: [f32; 3],
    pub thickness: f32,
    pub wind_bend_weight: f32,
    pub wind_tip_weight: f32,
    /// Phase offset in turns.
    pub wind_phase: f32,
    pub accumulation_weight: f32,
    pub cluster_id: u32,
    pub part_flags: u32,
}

impl Default for MeshAuxVertex {
    fn default() -> Self {
        Self {
            geo_normal: Vec3::Y.to_array(),
            thickness: 0.0,
            wind_bend_weight: 0.0,
            wind_tip_weight: 0.0,
            wind_phase: 0.0,
            accumulation_weight: 0.0,
            cluster_id: 0,
            part_flags: 0,
        }
    }
}

/// Dense auxiliary data in base-vertex order.
pub type AuxVertexStream3d = Vec<MeshAuxVertex>;

/// One position, normal, or tangent morph stream in base vertex order.
#[derive(Debug, Clone, PartialEq)]
pub enum MorphDelta3d {
    /// One delta per base vertex.
    Dense(Vec<Vec3>),
    /// One delta per listed vertex. Indices are strictly increasing, and omitted vertices have
    /// zero delta.
    Sparse {
        indices: Vec<u32>,
        values: Vec<Vec3>,
    },
}

/// The streams of one morph target. Absent streams leave the corresponding base data unchanged.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct MeshMorphTarget {
    pub positions: Option<MorphDelta3d>,
    pub normals: Option<MorphDelta3d>,
    /// XYZ deltas. The handedness component of each base tangent is preserved.
    pub tangents: Option<MorphDelta3d>,
}

/// An indexed mesh with validated submeshes and a derived local-space bounding box.
#[derive(Debug, Clone, PartialEq)]
pub struct MeshAsset {
    geometry: std::sync::Arc<()>,
    positions: Vec<Vec3>,
    indices: Indices,
    topology: MeshTopology,
    submeshes: Vec<SubMeshRange>,
    attributes: MeshAttributes,
    aux: Option<AuxVertexStream3d>,
    bounds: Aabb3d,
    morph_targets: Vec<MeshMorphTarget>,
    default_morph_weights: Vec<f32>,
}

impl MeshAsset {
    /// Weak cache identity shared by clones of the immutable positions, indices and draw ranges.
    #[must_use]
    pub fn geometry_identity(&self) -> std::sync::Weak<()> {
        std::sync::Arc::downgrade(&self.geometry)
    }

    /// Takes ownership of the streams and validates their shape, values, and indices.
    pub fn new(
        positions: Vec<Vec3>,
        indices: Vec<u32>,
        attributes: MeshAttributes,
    ) -> Result<Self, MeshAssetError> {
        Self::from_streams(
            positions,
            Indices::U32(indices),
            attributes,
            MeshTopology::TriangleList,
            Vec::new(),
        )
    }

    /// An empty submesh list draws the whole index stream.
    pub fn from_streams(
        positions: Vec<Vec3>,
        indices: Indices,
        attributes: MeshAttributes,
        topology: MeshTopology,
        submeshes: Vec<SubMeshRange>,
    ) -> Result<Self, MeshAssetError> {
        let count = positions.len();
        let index_count = Self::validate_counts(count, indices.len(), topology)?;
        let stride = topology.stride();
        for (index, vertex) in indices.iter().enumerate() {
            if vertex as usize >= count {
                return Err(MeshAssetError::IndexOutOfBounds { index, vertex });
            }
        }
        let mut previous_end = 0;
        for (slot, range) in submeshes.iter().enumerate() {
            let end = range.first_index.checked_add(range.index_count);
            if range.first_index < previous_end
                || !range.first_index.is_multiple_of(stride)
                || range.index_count == 0
                || !range.index_count.is_multiple_of(stride)
                || end.is_none_or(|end| end > index_count)
            {
                return Err(MeshAssetError::InvalidSubmesh(slot));
            }
            previous_end = end.expect("validated index range");
        }
        let mut min = positions[0];
        let mut max = min;
        for (vertex, &position) in positions.iter().enumerate() {
            if !position.is_finite() {
                return Err(MeshAssetError::InvalidAttribute {
                    attribute: "position",
                    vertex,
                });
            }
            min = min.min(position);
            max = max.max(position);
        }
        let bounds = Aabb3d::new(min, max).ok_or(MeshAssetError::InvalidBounds)?;
        check_stream("normal", &attributes.normals, count, |v| v.is_normalized())?;
        check_stream("tangent", &attributes.tangents, count, |v| {
            v.truncate().is_normalized() && v.w.abs() == 1.0
        })?;
        check_stream("UV 0", &attributes.tex_coords_0, count, |v| v.is_finite())?;
        check_stream("UV 1", &attributes.tex_coords_1, count, |v| v.is_finite())?;
        check_stream("color", &attributes.colors, count, |v| {
            v.to_array().into_iter().all(in_unit_interval)
        })?;
        check_stream("skin weights", &attributes.skin, count, |v| {
            v.weights.into_iter().all(in_unit_interval)
                && (v.weights.iter().sum::<f32>() - 1.0).abs() <= 1e-4
        })?;
        Ok(Self {
            geometry: std::sync::Arc::new(()),
            positions,
            indices,
            topology,
            submeshes,
            attributes,
            aux: None,
            bounds,
            morph_targets: Vec::new(),
            default_morph_weights: Vec::new(),
        })
    }

    pub(super) fn validate_counts(
        vertices: usize,
        indices: usize,
        topology: MeshTopology,
    ) -> Result<u32, MeshAssetError> {
        if vertices == 0 || u32::try_from(vertices).is_err() {
            return Err(MeshAssetError::InvalidVertexCount(vertices));
        }
        let index_count =
            u32::try_from(indices).map_err(|_| MeshAssetError::InvalidIndexCount(indices))?;
        if index_count == 0 || !index_count.is_multiple_of(topology.stride()) {
            return Err(MeshAssetError::InvalidIndexCount(indices));
        }
        Ok(index_count)
    }

    /// Replaces the morph targets and their defaults. Each target has one finite weight and can
    /// contain zero or more streams. Weights may be negative or exceed one.
    pub fn with_morph_targets(
        mut self,
        targets: Vec<MeshMorphTarget>,
        default_weights: Vec<f32>,
    ) -> Result<Self, MeshAssetError> {
        if u32::try_from(targets.len()).is_err() {
            return Err(MeshAssetError::TooManyMorphTargets(targets.len()));
        }
        if targets.len() != default_weights.len() {
            return Err(MeshAssetError::MorphWeightCount {
                expected: targets.len(),
                actual: default_weights.len(),
            });
        }
        if let Some(target) = default_weights
            .iter()
            .position(|weight| !weight.is_finite())
        {
            return Err(MeshAssetError::NonFiniteMorphWeight { target });
        }
        for (target, streams) in targets.iter().enumerate() {
            for (attribute, stream, has_base) in [
                ("position", &streams.positions, true),
                (
                    "normal",
                    &streams.normals,
                    self.attributes.normals.is_some(),
                ),
                (
                    "tangent",
                    &streams.tangents,
                    self.attributes.tangents.is_some(),
                ),
            ] {
                if let Some(delta) = stream {
                    if !has_base {
                        return Err(MeshAssetError::MissingMorphBase { target, attribute });
                    }
                    validate_morph_delta(delta, self.positions.len(), target, attribute)?;
                }
            }
        }
        self.morph_targets = targets;
        self.default_morph_weights = default_weights;
        Ok(self)
    }

    #[must_use]
    pub fn positions(&self) -> &[Vec3] {
        &self.positions
    }

    #[must_use]
    pub fn indices(&self) -> &Indices {
        &self.indices
    }

    #[must_use]
    pub const fn topology(&self) -> MeshTopology {
        self.topology
    }

    #[must_use]
    pub fn submeshes(&self) -> &[SubMeshRange] {
        &self.submeshes
    }

    /// Index ranges submitted for drawing, in order. An empty submesh table draws all indices.
    pub fn draw_index_ranges(&self) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
        self.submeshes
            .is_empty()
            .then_some(0..self.indices.len())
            .into_iter()
            .chain(self.submeshes.iter().map(|range| {
                let start = range.first_index as usize;
                start..start + range.index_count as usize
            }))
    }

    /// Vertex indices of drawn triangles. Line and point meshes yield no triangles.
    pub fn draw_triangles(&self) -> impl Iterator<Item = [u32; 3]> + '_ {
        let index = |i| match &self.indices {
            Indices::U16(indices) => u32::from(indices[i]),
            Indices::U32(indices) => indices[i],
        };
        self.draw_index_ranges()
            .filter(|_| self.topology == MeshTopology::TriangleList)
            .flat_map(move |range| {
                range
                    .step_by(3)
                    .map(move |i| [index(i), index(i + 1), index(i + 2)])
            })
    }

    #[must_use]
    pub const fn attributes(&self) -> &MeshAttributes {
        &self.attributes
    }

    /// Replaces the optional stream, validating one row per vertex and all numeric lanes.
    pub fn with_aux(mut self, aux: Option<AuxVertexStream3d>) -> Result<Self, MeshAssetError> {
        check_stream("auxiliary data", &aux, self.positions.len(), |value| {
            Vec3::from_array(value.geo_normal).is_normalized()
                && value.wind_phase.is_finite()
                && [
                    value.thickness,
                    value.wind_bend_weight,
                    value.wind_tip_weight,
                    value.accumulation_weight,
                ]
                .into_iter()
                .all(in_unit_interval)
        })?;
        self.aux = aux;
        Ok(self)
    }

    #[must_use]
    pub fn aux(&self) -> Option<&[MeshAuxVertex]> {
        self.aux.as_deref()
    }

    #[must_use]
    pub fn morph_targets(&self) -> &[MeshMorphTarget] {
        &self.morph_targets
    }

    #[must_use]
    pub fn default_morph_weights(&self) -> &[f32] {
        &self.default_morph_weights
    }

    /// Local-space bounds of the base positions.
    #[must_use]
    pub const fn bounds(&self) -> Aabb3d {
        self.bounds
    }

    /// Checks the mesh's skin streams against a resolved skeleton's joint palette.
    /// All four joint indices are checked because a skinning implementation may fetch zero-weight
    /// influences as well.
    pub fn validate_skin(&self, skeleton: &SkeletonAsset) -> Result<(), MeshAssetError> {
        let skin = self
            .attributes
            .skin
            .as_ref()
            .ok_or(MeshAssetError::MissingSkin)?;
        for (vertex, influences) in skin.iter().enumerate() {
            for joint in influences.joints {
                if usize::from(joint) >= skeleton.joints().len() {
                    return Err(MeshAssetError::JointOutOfBounds { vertex, joint });
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MeshAssetError {
    #[error("invalid mesh vertex count {0}")]
    InvalidVertexCount(usize),
    #[error("mesh index count {0} must describe complete primitives and fit in a u32")]
    InvalidIndexCount(usize),
    #[error("submesh {0} is empty, unordered, overlapping, unaligned, or outside the index stream")]
    InvalidSubmesh(usize),
    #[error("mesh index {index} refers to out-of-range vertex {vertex}")]
    IndexOutOfBounds { index: usize, vertex: u32 },
    #[error("mesh {attribute} stream has {actual} values, expected {expected}")]
    AttributeLength {
        attribute: &'static str,
        expected: usize,
        actual: usize,
    },
    #[error("mesh vertex {vertex} has an invalid {attribute}")]
    InvalidAttribute {
        attribute: &'static str,
        vertex: usize,
    },
    #[error("mesh bounds must be finite and ordered")]
    InvalidBounds,
    #[error("a skinned mesh requires per-vertex skin data")]
    MissingSkin,
    #[error("mesh vertex {vertex} refers to out-of-range joint {joint}")]
    JointOutOfBounds { vertex: usize, joint: u16 },
    #[error("too many mesh morph targets to index: {0}")]
    TooManyMorphTargets(usize),
    #[error("mesh has {actual} default morph weights, expected {expected}")]
    MorphWeightCount { expected: usize, actual: usize },
    #[error("mesh morph target {target} has a nonfinite default weight")]
    NonFiniteMorphWeight { target: usize },
    #[error("mesh morph target {target} requires a base {attribute} stream")]
    MissingMorphBase {
        target: usize,
        attribute: &'static str,
    },
    #[error(
        "mesh morph target {target} {attribute} stream has {actual} deltas, expected {expected}"
    )]
    MorphDeltaCount {
        target: usize,
        attribute: &'static str,
        expected: usize,
        actual: usize,
    },
    #[error("mesh morph target {target} {attribute} index {vertex} is unordered or out of bounds")]
    InvalidMorphIndex {
        target: usize,
        attribute: &'static str,
        vertex: u32,
    },
    #[error("mesh morph target {target} has a nonfinite {attribute} delta at vertex {vertex}")]
    NonFiniteMorphDelta {
        target: usize,
        attribute: &'static str,
        vertex: usize,
    },
}

fn check_stream<T>(
    attribute: &'static str,
    stream: &Option<Vec<T>>,
    expected: usize,
    valid: impl Fn(&T) -> bool,
) -> Result<(), MeshAssetError> {
    if let Some(values) = stream {
        if values.len() != expected {
            return Err(MeshAssetError::AttributeLength {
                attribute,
                expected,
                actual: values.len(),
            });
        }
        if let Some(vertex) = values.iter().position(|value| !valid(value)) {
            return Err(MeshAssetError::InvalidAttribute { attribute, vertex });
        }
    }
    Ok(())
}

fn validate_morph_delta(
    delta: &MorphDelta3d,
    vertex_count: usize,
    target: usize,
    attribute: &'static str,
) -> Result<(), MeshAssetError> {
    let (indices, values, expected) = match delta {
        MorphDelta3d::Dense(values) => (None, values, vertex_count),
        MorphDelta3d::Sparse { indices, values } => (Some(indices), values, indices.len()),
    };
    if values.len() != expected {
        return Err(MeshAssetError::MorphDeltaCount {
            target,
            attribute,
            expected,
            actual: values.len(),
        });
    }
    if let Some(indices) = indices {
        let mut previous = None;
        for &vertex in indices {
            if vertex as usize >= vertex_count || previous.is_some_and(|prev| vertex <= prev) {
                return Err(MeshAssetError::InvalidMorphIndex {
                    target,
                    attribute,
                    vertex,
                });
            }
            previous = Some(vertex);
        }
    }
    if let Some(index) = values.iter().position(|delta| !delta.is_finite()) {
        return Err(MeshAssetError::NonFiniteMorphDelta {
            target,
            attribute,
            vertex: indices.map_or(index, |indices| indices[index] as usize),
        });
    }
    Ok(())
}
