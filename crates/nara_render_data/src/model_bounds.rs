//! Shared pure-CPU 3D model bounds and deterministic placement contracts.
//!
//! Render extraction, 3D physics colliders, navigation baking, light baking,
//! offline spatial queries, `nara asset plan`, and live runtime inspection all
//! consume these exact bounds and placement rules so asset fitting never drifts
//! across subsystems.

use nara_asset::model::{MeshAsset, ModelAsset};
use nara_core::{Aabb3d, Affine3A, Vec3};
use nara_scene::spatial::Transform;
use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum ModelPlacementError {
    #[error("model has empty or non-finite local bounds")]
    EmptyBounds,
    #[error("model placement target dimension must be finite and positive")]
    InvalidTargetDimension,
    #[error("model extent along the requested fit axis is zero")]
    DegenerateAxisExtent,
}

/// Pure-CPU local-space bounds of an authored or imported 3D model.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelBounds3d {
    pub local_aabb: Aabb3d,
}

#[cfg(feature = "serde")]
impl serde::Serialize for ModelBounds3d {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(serde::Serialize)]
        struct Wire {
            min: [f32; 3],
            max: [f32; 3],
        }
        Wire {
            min: self.local_aabb.min().to_array(),
            max: self.local_aabb.max().to_array(),
        }
        .serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for ModelBounds3d {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        struct Wire {
            min: [f32; 3],
            max: [f32; 3],
        }
        let wire = Wire::deserialize(deserializer)?;
        let aabb = Aabb3d::new(Vec3::from_array(wire.min), Vec3::from_array(wire.max)).ok_or_else(
            || serde::de::Error::custom("invalid non-finite or inverted ModelBounds3d"),
        )?;
        Ok(Self::new(aabb))
    }
}

impl ModelBounds3d {
    /// Creates model bounds from a finite local-space AABB.
    #[must_use]
    pub const fn new(local_aabb: Aabb3d) -> Self {
        Self { local_aabb }
    }

    /// Computes combined local-space bounds across an iterator of mesh-local AABBs
    /// transformed into model root space.
    #[must_use]
    pub fn from_transformed_aabbs(
        aabbs: impl IntoIterator<Item = (Affine3A, Aabb3d)>,
    ) -> Option<Self> {
        let mut min = Vec3::splat(f32::INFINITY);
        let mut max = Vec3::splat(f32::NEG_INFINITY);
        let mut any = false;
        for (world_from_local, aabb) in aabbs {
            let transformed = transform_aabb(world_from_local, aabb)?;
            min = min.min(transformed.min());
            max = max.max(transformed.max());
            any = true;
        }
        any.then(|| Aabb3d::new(min, max)).flatten().map(Self::new)
    }

    /// Computes combined rest-pose model-root bounds from a [`ModelAsset`] and a
    /// resolver supplying each referenced primitive's [`MeshAsset`] bounds.
    #[must_use]
    pub fn from_model_with_mesh_bounds<'a>(
        model: &ModelAsset,
        mut mesh_bounds: impl FnMut(nara_asset::AssetProductRef) -> Option<Aabb3d>,
    ) -> Option<Self> {
        let nodes = model.nodes();
        if nodes.is_empty() {
            return None;
        }
        let mut world_from_node = vec![Affine3A::IDENTITY; nodes.len()];
        let mut computed = vec![false; nodes.len()];
        for idx in 0..nodes.len() {
            resolve_node_affine(nodes, idx, &mut world_from_node, &mut computed);
        }
        let mut pairs = Vec::new();
        for (idx, node) in nodes.iter().enumerate() {
            for primitive in &node.primitives {
                if let Some(aabb) = mesh_bounds(primitive.mesh) {
                    pairs.push((world_from_node[idx], aabb));
                }
            }
        }
        Self::from_transformed_aabbs(pairs)
    }

    /// Convenience helper resolving mesh bounds directly from cooked [`MeshAsset`]s.
    #[must_use]
    pub fn from_model_and_meshes<'a>(
        model: &ModelAsset,
        mut get_mesh: impl FnMut(nara_asset::AssetProductRef) -> Option<&'a MeshAsset>,
    ) -> Option<Self> {
        Self::from_model_with_mesh_bounds(model, |mesh_ref| Some(get_mesh(mesh_ref)?.bounds()))
    }

    #[must_use]
    pub fn min(self) -> Vec3 {
        self.local_aabb.min()
    }

    #[must_use]
    pub fn max(self) -> Vec3 {
        self.local_aabb.max()
    }

    #[must_use]
    pub fn dimensions(self) -> Vec3 {
        self.local_aabb.max() - self.local_aabb.min()
    }

    #[must_use]
    pub fn center(self) -> Vec3 {
        (self.local_aabb.min() + self.local_aabb.max()) * 0.5
    }

    #[must_use]
    pub fn bottom_center(self) -> Vec3 {
        let center = self.center();
        Vec3::new(center.x, self.local_aabb.min().y, center.z)
    }

    /// Transforms these local bounds into world space using an ordinary [`Transform`].
    #[must_use]
    pub fn world_aabb(self, transform: &Transform) -> Option<Aabb3d> {
        transform_aabb(
            Affine3A::from_scale_rotation_translation(
                transform.scale,
                transform.rotation,
                transform.translation,
            ),
            self.local_aabb,
        )
    }
}

/// How [`ModelPlacement3d`] scales a model from its authored local bounds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ModelScalePolicy {
    #[default]
    Preserve,
    Uniform(f32),
    FitHeight(f32),
    FitMaxExtent(f32),
}

/// How [`ModelPlacement3d`] aligns the scaled model pivot relative to its local bounds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ModelGroundPolicy {
    #[default]
    PreservePivot,
    /// Places the horizontal center at `X = 0, Z = 0` and rests `min.y` flush on `Y = 0`.
    AlignMinYToZero,
    /// Centers the bounding box at `(0, 0, 0)`.
    CenterOrigin,
}

/// Canonical CPU placement result shared across render, physics, nav, bake, and asset plans.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ModelPlacement3d {
    pub local_bounds: ModelBounds3d,
    pub uniform_scale: f32,
    /// Translation applied in the model's local parent space (after scaling) to realize
    /// the requested grounding/origin policy.
    pub pivot_offset: Vec3,
    pub fitted_bounds: ModelBounds3d,
}

impl ModelPlacement3d {
    /// Computes deterministic uniform scaling and grounding offset for a model's local bounds.
    pub fn compute(
        local_bounds: ModelBounds3d,
        scale_policy: ModelScalePolicy,
        ground_policy: ModelGroundPolicy,
    ) -> Result<Self, ModelPlacementError> {
        let dims = local_bounds.dimensions();
        if !dims.is_finite() || dims.cmplt(Vec3::ZERO).any() {
            return Err(ModelPlacementError::EmptyBounds);
        }
        let uniform_scale = match scale_policy {
            ModelScalePolicy::Preserve => 1.0,
            ModelScalePolicy::Uniform(scale) => {
                if !scale.is_finite() || scale <= 0.0 {
                    return Err(ModelPlacementError::InvalidTargetDimension);
                }
                scale
            }
            ModelScalePolicy::FitHeight(target_height) => {
                if !target_height.is_finite() || target_height <= 0.0 {
                    return Err(ModelPlacementError::InvalidTargetDimension);
                }
                if dims.y <= f32::EPSILON {
                    return Err(ModelPlacementError::DegenerateAxisExtent);
                }
                target_height / dims.y
            }
            ModelScalePolicy::FitMaxExtent(target_extent) => {
                if !target_extent.is_finite() || target_extent <= 0.0 {
                    return Err(ModelPlacementError::InvalidTargetDimension);
                }
                let max_extent = dims.max_element();
                if max_extent <= f32::EPSILON {
                    return Err(ModelPlacementError::DegenerateAxisExtent);
                }
                target_extent / max_extent
            }
        };

        let scaled_min = local_bounds.min() * uniform_scale;
        let scaled_max = local_bounds.max() * uniform_scale;
        let scaled_center = (scaled_min + scaled_max) * 0.5;
        let pivot_offset = match ground_policy {
            ModelGroundPolicy::PreservePivot => Vec3::ZERO,
            ModelGroundPolicy::AlignMinYToZero => {
                Vec3::new(-scaled_center.x, -scaled_min.y, -scaled_center.z)
            }
            ModelGroundPolicy::CenterOrigin => -scaled_center,
        };
        let fitted_aabb = Aabb3d::new(scaled_min + pivot_offset, scaled_max + pivot_offset)
            .ok_or(ModelPlacementError::EmptyBounds)?;
        Ok(Self {
            local_bounds,
            uniform_scale,
            pivot_offset,
            fitted_bounds: ModelBounds3d::new(fitted_aabb),
        })
    }

    /// Returns the local child [`Transform`] encoding this placement (scale + pivot offset).
    #[must_use]
    pub fn local_transform(self) -> Transform {
        Transform::from_translation(self.pivot_offset).with_scale(Vec3::splat(self.uniform_scale))
    }

    /// Composes a world anchor [`Transform`] with this placement's local scale & pivot offset.
    #[must_use]
    pub fn placed_transform(self, world_anchor: &Transform) -> Transform {
        let local = self.local_transform();
        Transform::from_translation(
            world_anchor.translation
                + world_anchor.rotation * (world_anchor.scale * local.translation),
        )
        .with_rotation(world_anchor.rotation)
        .with_scale(world_anchor.scale * local.scale)
    }

    /// Computes the exact world-space [`Aabb3d`] after applying this placement at `world_anchor`.
    #[must_use]
    pub fn placed_world_aabb(self, world_anchor: &Transform) -> Option<Aabb3d> {
        let placed = self.placed_transform(world_anchor);
        self.local_bounds.world_aabb(&placed)
    }
}

fn resolve_node_affine(
    nodes: &[nara_asset::model::ModelNode],
    idx: usize,
    out: &mut [Affine3A],
    computed: &mut [bool],
) -> Affine3A {
    if computed[idx] {
        return out[idx];
    }
    let node = &nodes[idx];
    let local = node.local_transform;
    // Mark computed before recursing to guard against malformed cyclic parent links.
    computed[idx] = true;
    let world = match node.parent {
        Some(parent) if (parent as usize) < nodes.len() && (parent as usize) != idx => {
            resolve_node_affine(nodes, parent as usize, out, computed) * local
        }
        _ => local,
    };
    out[idx] = world;
    world
}

fn transform_aabb(affine: Affine3A, aabb: Aabb3d) -> Option<Aabb3d> {
    let min = aabb.min();
    let max = aabb.max();
    let mut world_min = Vec3::splat(f32::INFINITY);
    let mut world_max = Vec3::splat(f32::NEG_INFINITY);
    for ix in 0..2 {
        for iy in 0..2 {
            for iz in 0..2 {
                let corner = Vec3::new(
                    if ix == 0 { min.x } else { max.x },
                    if iy == 0 { min.y } else { max.y },
                    if iz == 0 { min.z } else { max.z },
                );
                let p = affine.transform_point3(corner);
                if !p.is_finite() {
                    return None;
                }
                world_min = world_min.min(p);
                world_max = world_max.max(p);
            }
        }
    }
    Aabb3d::new(world_min, world_max)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_fits_height_and_grounds_min_y_to_zero() {
        let raw = ModelBounds3d::new(
            Aabb3d::new(Vec3::new(-1.0, 0.5, -2.0), Vec3::new(3.0, 4.5, 2.0)).unwrap(),
        );
        let placement = ModelPlacement3d::compute(
            raw,
            ModelScalePolicy::FitHeight(2.0),
            ModelGroundPolicy::AlignMinYToZero,
        )
        .unwrap();
        assert!((placement.uniform_scale - 0.5).abs() < 1e-6);
        assert!((placement.fitted_bounds.min().y).abs() < 1e-6);
        assert!((placement.fitted_bounds.max().y - 2.0).abs() < 1e-6);
        assert!((placement.fitted_bounds.center().x).abs() < 1e-6);
        assert!((placement.fitted_bounds.center().z).abs() < 1e-6);
        let world = placement
            .placed_world_aabb(&Transform::from_xyz(10.0, 3.0, -4.0))
            .unwrap();
        assert!((world.min().y - 3.0).abs() < 1e-5);
        assert!((world.max().y - 5.0).abs() < 1e-5);
    }
}
