//! GPU-independent indexed 2D geometry and its authored scene component.

use std::{collections::TryReserveError, sync::Arc};

use nara_asset::AssetProductRef;
use nara_core::{Color, Vec2};
use nara_ecs::Component;
use nara_reflect::Schema;
use nara_scene::spatial::Transform;

use crate::AlphaMode;
pub use crate::SkinWeight2d;

mod cooked;
mod procedural;
#[cfg(feature = "runtime")]
mod runtime_loader;
#[cfg(feature = "authoring")]
mod source;

#[cfg(feature = "runtime")]
pub use runtime_loader::Mesh2dLoader;
#[cfg(feature = "authoring")]
pub use source::{MAX_MESH2D_SOURCE_BYTES, Mesh2dSourceDocument, register_mesh2d_importer};

pub const MAX_MESH2D_VERTICES: usize = 1_048_576;
pub const MAX_MESH2D_INDICES: usize = 3_145_728;

/// Linear RGBA vertex color for procedural geometry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mesh2dColor([f32; 4]);

impl From<Color> for Mesh2dColor {
    fn from(color: Color) -> Self {
        Self([color.r, color.g, color.b, color.a])
    }
}

impl From<[f32; 4]> for Mesh2dColor {
    fn from(channels: [f32; 4]) -> Self {
        Self(channels)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct Mesh2dVertex {
    #[cfg_attr(feature = "authoring", serde(deserialize_with = "source::vector"))]
    pub position: Vec2,
    #[cfg_attr(feature = "authoring", serde(deserialize_with = "source::vector"))]
    pub uv: Vec2,
    /// Linear RGB with straight alpha.
    pub color: [f32; 4],
}

impl Mesh2dVertex {
    fn is_finite(self) -> bool {
        self.position.is_finite() && self.uv.is_finite() && self.color.iter().all(|c| c.is_finite())
    }
}

/// An immutable triangle list. Clones share the validated geometry and its bounds.
#[derive(Debug, Clone, PartialEq)]
pub struct Mesh2dAsset(Arc<Geometry>);

#[derive(Debug, PartialEq)]
struct Geometry {
    vertices: Vec<Mesh2dVertex>,
    indices: Vec<u32>,
    bounds_min: Vec2,
    bounds_max: Vec2,
    skin: Option<SkinWeights>,
    // Empty for ordinary meshes. Material opacity is independent of geometric coverage.
    fringe: Vec<u8>,
}

#[derive(Debug, PartialEq)]
struct SkinWeights {
    vertices: Vec<SkinWeight2d>,
    joints: Vec<u16>,
}

impl Mesh2dAsset {
    pub fn new(vertices: Vec<Mesh2dVertex>, indices: Vec<u32>) -> Result<Self, Mesh2dError> {
        Self::build(vertices, indices, None)
    }

    /// Builds weighted geometry with one set of influences per vertex. Nonzero weights must
    /// be finite, nonnegative and sum to one within `1e-4`.
    pub fn new_skinned(
        vertices: Vec<Mesh2dVertex>,
        indices: Vec<u32>,
        skin_weights: Vec<SkinWeight2d>,
    ) -> Result<Self, Mesh2dError> {
        Self::build(vertices, indices, Some(skin_weights))
    }

    fn build(
        vertices: Vec<Mesh2dVertex>,
        indices: Vec<u32>,
        skin_weights: Option<Vec<SkinWeight2d>>,
    ) -> Result<Self, Mesh2dError> {
        validate_counts(vertices.len(), indices.len())?;
        let bounds = validate_geometry(
            vertices.iter().copied(),
            indices.iter().copied(),
            vertices.len(),
        )?;
        let skin = skin_weights
            .map(|weights| {
                if weights.len() != vertices.len() {
                    return Err(Mesh2dError::SkinWeightCount {
                        vertices: vertices.len(),
                        weights: weights.len(),
                    });
                }
                let joints = validate_weights(weights.iter().copied())?;
                Ok(SkinWeights {
                    vertices: weights,
                    joints,
                })
            })
            .transpose()?;
        Ok(Self::from_validated(vertices, indices, bounds, skin))
    }

    fn from_validated(
        vertices: Vec<Mesh2dVertex>,
        indices: Vec<u32>,
        (bounds_min, bounds_max): (Vec2, Vec2),
        skin: Option<SkinWeights>,
    ) -> Self {
        Self(Arc::new(Geometry {
            vertices,
            indices,
            bounds_min,
            bounds_max,
            fringe: Vec::new(),
            skin,
        }))
    }

    #[must_use]
    pub fn vertices(&self) -> &[Mesh2dVertex] {
        &self.0.vertices
    }

    #[must_use]
    pub fn indices(&self) -> &[u32] {
        &self.0.indices
    }

    /// Triangle indices for picking, excluding analytic feather triangles.
    pub fn solid_triangles(&self) -> impl Iterator<Item = &[u32; 3]> {
        let fringe = &self.0.fringe;
        self.indices()
            .as_chunks::<3>()
            .0
            .iter()
            .filter(move |tri| fringe.is_empty() || tri.iter().all(|&i| fringe[i as usize] == 0))
    }

    fn with_fringe(mut self, fringe: Vec<u8>) -> Result<Self, Mesh2dError> {
        if fringe.contains(&1) {
            let geometry = Arc::get_mut(&mut self.0).expect("freshly constructed geometry");
            let (min, max) = geometry
                .vertices
                .iter()
                .zip(&fringe)
                .filter(|(_, flag)| **flag == 0)
                .fold((Vec2::INFINITY, Vec2::NEG_INFINITY), |(lo, hi), (v, _)| {
                    (lo.min(v.position), hi.max(v.position))
                });
            if !min.is_finite() {
                return Err(Mesh2dError::InvalidGeometry("mesh has no solid vertices"));
            }
            geometry.bounds_min = min;
            geometry.bounds_max = max;
            geometry.fringe = fringe;
        }
        Ok(self)
    }

    #[must_use]
    pub fn skin_weights(&self) -> Option<&[SkinWeight2d]> {
        self.0.skin.as_ref().map(|skin| skin.vertices.as_slice())
    }

    /// One past the largest joint index with nonzero weight. Unskinned meshes return zero.
    #[must_use]
    pub fn required_joint_count(&self) -> usize {
        self.required_joints()
            .last()
            .map_or(0, |&index| usize::from(index) + 1)
    }

    /// Sorted joint indices referenced by positive weights. Palette holes are not required.
    #[must_use]
    pub fn required_joints(&self) -> &[u16] {
        self.0
            .skin
            .as_ref()
            .map_or(&[], |skin| skin.joints.as_slice())
    }

    #[must_use]
    pub fn bounds_min(&self) -> Vec2 {
        self.0.bounds_min
    }

    #[must_use]
    pub fn bounds_max(&self) -> Vec2 {
        self.0.bounds_max
    }
}

/// A scene's durable mesh and optional texture references.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[require(Transform)]
#[schema(id = "nara.Mesh2dSource", version = 1)]
pub struct Mesh2dSource {
    pub mesh: AssetProductRef,
    #[schema(default)]
    pub texture: Option<AssetProductRef>,
    #[schema(default = Color::WHITE)]
    pub tint: Color,
    #[schema(default = AlphaMode::Blend(nara_asset::BlendMode::Straight))]
    pub alpha_mode: AlphaMode,
    /// Added to the entity's world Z for painter ordering.
    #[schema(default)]
    pub z_order: f32,
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Mesh2dError {
    #[error(transparent)]
    Path(#[from] nara_core::geom2d::Geom2dError),
    #[error("mesh vertex count {count} is outside 1..={MAX_MESH2D_VERTICES}")]
    VertexCount { count: usize },
    #[error(
        "mesh index count {count} must be a positive multiple of three up to {MAX_MESH2D_INDICES}"
    )]
    IndexCount { count: usize },
    #[error("mesh vertex {index} contains a non-finite component")]
    NonFiniteVertex { index: usize },
    #[error("mesh index {index} is outside the vertex list")]
    InvalidIndex { index: u32 },
    #[error("mesh has {weights} sets of skin weights for {vertices} vertices")]
    SkinWeightCount { vertices: usize, weights: usize },
    #[error("mesh vertex {vertex} has invalid skin weights")]
    InvalidSkinWeight { vertex: usize },
    #[error("invalid procedural mesh: {0}")]
    InvalidGeometry(&'static str),
    #[error("invalid cooked mesh: {0}")]
    InvalidCooked(&'static str),
    #[error("unsupported mesh version {0}")]
    UnsupportedVersion(u16),
    #[error("could not allocate mesh data: {0}")]
    Capacity(#[from] TryReserveError),
    #[cfg(feature = "authoring")]
    #[error("mesh source exceeds the {MAX_MESH2D_SOURCE_BYTES}-byte limit")]
    SourceTooLarge,
    #[cfg(feature = "authoring")]
    #[error("mesh source is not UTF-8: {0}")]
    SourceUtf8(#[from] std::str::Utf8Error),
    #[cfg(feature = "authoring")]
    #[error("invalid mesh source: {0}")]
    Ron(#[from] ron::error::SpannedError),
    #[cfg(feature = "runtime")]
    #[error("loading mesh source requires the 'authoring' feature")]
    SourceDisabled,
}

fn validate_weights(
    weights: impl IntoIterator<Item = SkinWeight2d>,
) -> Result<Vec<u16>, Mesh2dError> {
    const WORD_BITS: usize = u64::BITS as usize;
    let mut used = [0_u64; (u16::MAX as usize + 1) / WORD_BITS];
    for (vertex, skin) in weights.into_iter().enumerate() {
        let sum: f32 = skin.weights.iter().sum();
        if !sum.is_finite()
            || (sum - 1.0).abs() > 1e-4
            || skin.weights.iter().any(|&weight| weight < 0.0)
        {
            return Err(Mesh2dError::InvalidSkinWeight { vertex });
        }
        for (joint, weight) in skin.joints.into_iter().zip(skin.weights) {
            if weight > 0.0 {
                let index = usize::from(joint);
                used[index / WORD_BITS] |= 1 << (index % WORD_BITS);
            }
        }
    }
    let mut joints = Vec::new();
    joints.try_reserve_exact(used.iter().map(|word| word.count_ones() as usize).sum())?;
    for (index, mut word) in used.into_iter().enumerate() {
        while word != 0 {
            joints.push((index * WORD_BITS + word.trailing_zeros() as usize) as u16);
            word &= word - 1;
        }
    }
    Ok(joints)
}

fn validate_counts(vertex_count: usize, index_count: usize) -> Result<(), Mesh2dError> {
    if !(1..=MAX_MESH2D_VERTICES).contains(&vertex_count) {
        return Err(Mesh2dError::VertexCount {
            count: vertex_count,
        });
    }
    if !(3..=MAX_MESH2D_INDICES).contains(&index_count) || !index_count.is_multiple_of(3) {
        return Err(Mesh2dError::IndexCount { count: index_count });
    }
    Ok(())
}

fn validate_geometry(
    vertices: impl IntoIterator<Item = Mesh2dVertex>,
    indices: impl IntoIterator<Item = u32>,
    vertex_count: usize,
) -> Result<(Vec2, Vec2), Mesh2dError> {
    let mut bounds_min = Vec2::splat(f32::INFINITY);
    let mut bounds_max = Vec2::splat(f32::NEG_INFINITY);
    for (index, vertex) in vertices.into_iter().enumerate() {
        if !vertex.is_finite() {
            return Err(Mesh2dError::NonFiniteVertex { index });
        }
        bounds_min = bounds_min.min(vertex.position);
        bounds_max = bounds_max.max(vertex.position);
    }
    for index in indices {
        if index as usize >= vertex_count {
            return Err(Mesh2dError::InvalidIndex { index });
        }
    }
    Ok((bounds_min, bounds_max))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_reflect::ComponentValue;

    #[test]
    fn omitted_alpha_mode_round_trips_as_straight_blend() {
        let alpha_mode = AlphaMode::Blend(nara_asset::BlendMode::Straight);
        let mesh = Mesh2dSource {
            mesh: AssetProductRef::primary("0193f990-1111-7000-8001-000000000001".parse().unwrap()),
            texture: None,
            tint: Color::WHITE,
            alpha_mode,
            z_order: 0.0,
        };
        let ComponentValue::Map(mut fields) = mesh.encode_component().unwrap() else {
            panic!("mesh schema must encode a record");
        };
        fields.remove("alpha_mode");
        let mesh = Mesh2dSource::decode_component((&ComponentValue::Map(fields)).into()).unwrap();
        assert_eq!(mesh.alpha_mode, alpha_mode);
        assert_eq!(
            Mesh2dSource::decode_postcard(&mesh.encode_postcard().unwrap()).unwrap(),
            mesh
        );
    }
}
