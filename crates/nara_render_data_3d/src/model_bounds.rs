//! Shared pure-CPU 3D model bounds and deterministic placement contracts.
//!
//! Render extraction, 3D physics colliders, navigation baking, light baking,
//! offline spatial queries, `nara asset plan`, and live runtime inspection all
//! consume these exact bounds and placement rules so asset fitting never drifts
//! across subsystems.

use nara_asset::{
    AssetProductRef,
    model::{MeshAsset, ModelAsset, ModelNode, MorphDelta3d, SkeletonAsset},
};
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

    /// Combines rigid base-mesh boxes, requiring every primitive to resolve.
    /// Use [Self::from_model_with_meshes_and_skeletons] for morphs and skinning.
    #[must_use]
    pub fn from_model_with_mesh_bounds(
        model: &ModelAsset,
        mut mesh_bounds: impl FnMut(AssetProductRef) -> Option<Aabb3d>,
    ) -> Option<Self> {
        let world = node_transforms(model.nodes())?;
        let mut pairs = Vec::new();
        for (transform, node) in world.into_iter().zip(model.nodes()) {
            for primitive in &node.primitives {
                let aabb = mesh_bounds(primitive.mesh)?;
                pairs.push((transform, aabb));
            }
        }
        Self::from_transformed_aabbs(pairs)
    }

    /// Convenience helper resolving rigid base-mesh bounds directly from cooked [`MeshAsset`]s.
    #[must_use]
    pub fn from_model_and_meshes<'a>(
        model: &ModelAsset,
        mut get_mesh: impl FnMut(AssetProductRef) -> Option<&'a MeshAsset>,
    ) -> Option<Self> {
        Self::from_model_with_mesh_bounds(model, |mesh_ref| Some(get_mesh(mesh_ref)?.bounds()))
    }

    /// Exact vertex bounds for the model pose. Node weights override mesh defaults.
    /// Joint transforms already map into model space, so the mesh node transform
    /// applies only to unskinned vertices. Missing or inconsistent links return None.
    #[must_use]
    pub fn from_model_with_meshes_and_skeletons<'a>(
        model: &ModelAsset,
        mut get_mesh: impl FnMut(AssetProductRef) -> Option<&'a MeshAsset>,
        mut get_skeleton: impl FnMut(AssetProductRef) -> Option<&'a SkeletonAsset>,
    ) -> Option<Self> {
        let world = node_transforms(model.nodes())?;
        let mut bounds = None::<Aabb3d>;
        for (index, node) in model.nodes().iter().enumerate() {
            let mut palette = Vec::new();
            if let Some(skin) = &node.skin {
                let skeleton = get_skeleton(skin.skeleton)?;
                if skeleton.joints().len() != skin.joints.len() {
                    return None;
                }
                for (&id, joint) in skin.joints.iter().zip(skeleton.joints()) {
                    palette.push(*world.get(id as usize)? * joint.inverse_bind);
                }
            }
            for primitive in &node.primitives {
                let mesh = get_mesh(primitive.mesh)?;
                let weights = node
                    .morph_weights
                    .as_deref()
                    .unwrap_or(mesh.default_morph_weights());
                let b = posed_bounds(mesh, weights, world[index], &palette)?;
                bounds = Some(bounds.map_or(b, |old| old.union(b)));
            }
        }
        bounds.map(Self::new)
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
        self.local_aabb.center()
    }

    #[must_use]
    pub fn bottom_center(self) -> Vec3 {
        let center = self.center();
        Vec3::new(center.x, self.local_aabb.min().y, center.z)
    }

    /// Transforms these local bounds into world space using an ordinary [`Transform`].
    #[must_use]
    pub fn world_aabb(self, transform: &Transform) -> Option<Aabb3d> {
        if !transform.rotation.is_normalized()
            || !transform.translation.is_finite()
            || !transform.scale.is_finite()
        {
            return None;
        }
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
        let dims = local_bounds.max().as_dvec3() - local_bounds.min().as_dvec3();
        let fit = |target: f32, extent: f64| {
            if !target.is_finite() || target <= 0.0 {
                return Err(ModelPlacementError::InvalidTargetDimension);
            }
            if extent == 0.0 {
                return Err(ModelPlacementError::DegenerateAxisExtent);
            }
            Ok((f64::from(target) / extent) as f32)
        };
        let uniform_scale = match scale_policy {
            ModelScalePolicy::Preserve => 1.0,
            ModelScalePolicy::Uniform(scale) => scale,
            ModelScalePolicy::FitHeight(target) => fit(target, dims.y)?,
            ModelScalePolicy::FitMaxExtent(target) => fit(target, dims.max_element())?,
        };
        if !uniform_scale.is_finite() || uniform_scale <= 0.0 {
            return Err(ModelPlacementError::InvalidTargetDimension);
        }
        let scaled_min = local_bounds.min() * uniform_scale;
        let scaled_max = local_bounds.max() * uniform_scale;
        let scaled_center = Aabb3d::new(scaled_min, scaled_max)
            .ok_or(ModelPlacementError::EmptyBounds)?
            .center();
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

// ModelAsset validates the parent forest but does not require parent-first rows.
fn node_transforms(nodes: &[ModelNode]) -> Option<Vec<Affine3A>> {
    let mut world = vec![Affine3A::IDENTITY; nodes.len()];
    let mut computed = vec![false; nodes.len()];
    let mut path = Vec::new();
    for index in 0..nodes.len() {
        let mut cursor = Some(index);
        while let Some(i) = cursor {
            if *computed.get(i)? {
                break;
            }
            if path.len() >= nodes.len() {
                return None;
            }
            path.push(i);
            cursor = nodes[i].parent.map(|id| id as usize);
        }
        while let Some(i) = path.pop() {
            let node = &nodes[i];
            world[i] = node.parent.map_or(node.local_transform, |p| {
                world[p as usize] * node.local_transform
            });
            computed[i] = true;
        }
    }
    Some(world)
}

fn posed_bounds(
    mesh: &MeshAsset,
    weights: &[f32],
    transform: Affine3A,
    palette: &[Affine3A],
) -> Option<Aabb3d> {
    if weights.len() != mesh.morph_targets().len() {
        return None;
    }
    let mut min = Vec3::splat(f32::INFINITY);
    let mut max = Vec3::splat(f32::NEG_INFINITY);
    for (i, &base) in mesh.positions().iter().enumerate() {
        let mut p = base;
        for (target, &weight) in mesh.morph_targets().iter().zip(weights) {
            let delta = match &target.positions {
                None => continue,
                Some(MorphDelta3d::Dense(deltas)) => deltas[i],
                Some(MorphDelta3d::Sparse { indices, values }) => {
                    let Ok(j) = indices.binary_search(&(i as u32)) else {
                        continue;
                    };
                    values[j]
                }
            };
            p += delta * weight;
        }
        let point = if palette.is_empty() {
            transform.transform_point3(p)
        } else {
            let skin = mesh.attributes().skin.as_ref()?[i];
            let mut sum = Vec3::ZERO;
            for (slot, weight) in skin.joints.into_iter().zip(skin.weights) {
                if weight > 0. {
                    let matrix = palette.get(usize::from(slot))?;
                    sum += matrix.transform_point3(p) * weight;
                }
            }
            sum
        };
        if !point.is_finite() {
            return None;
        }
        min = min.min(point);
        max = max.max(point);
    }
    Aabb3d::new(min, max)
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

    use nara_asset::model::{
        MeshAttributes, MeshMorphTarget, ModelPrimitive, ModelSkin, SkeletonJoint, VertexSkin,
    };
    use nara_core::{AssetId, EntityUuid};
    use uuid::Uuid;

    fn product(i: u128) -> AssetProductRef {
        AssetProductRef::primary(AssetId::try_from_uuid(Uuid::from_u128(i)).unwrap())
    }

    fn node(i: u128, x: f32, mesh: Option<AssetProductRef>) -> ModelNode {
        ModelNode {
            id: EntityUuid::try_from_uuid(Uuid::from_u128(i)).unwrap(),
            name: String::new(),
            parent: None,
            local_transform: Affine3A::from_translation(Vec3::X * x),
            primitives: mesh
                .into_iter()
                .map(|mesh| ModelPrimitive {
                    mesh,
                    material: None,
                })
                .collect(),
            skin: None,
            morph_weights: None,
            camera: None,
            light: None,
        }
    }

    #[test]
    fn missing_distant_primitive_invalidates_whole_model() {
        let model = ModelAsset::new(vec![
            node(1, 0., Some(product(1))),
            node(2, 1e6, Some(product(2))),
        ])
        .unwrap();
        assert!(
            ModelBounds3d::from_model_with_mesh_bounds(&model, |id| {
                (id == product(1)).then(|| Aabb3d::new(Vec3::ZERO, Vec3::ONE).unwrap())
            })
            .is_none()
        );
    }

    #[test]
    fn cyclic_nodes_and_non_unit_rotations_are_rejected() {
        let mut nodes = [node(1, 0.0, None), node(2, 1.0, None)];
        nodes[0].parent = Some(1);
        nodes[1].parent = Some(0);
        assert!(node_transforms(&nodes).is_none());
        let bounds = ModelBounds3d {
            local_aabb: Aabb3d::new(Vec3::ZERO, Vec3::ONE).unwrap(),
        };
        let transform = Transform {
            rotation: nara_core::Quat::from_xyzw(0.0, 0.0, 0.0, 2.0),
            ..Default::default()
        };
        assert!(bounds.world_aabb(&transform).is_none());
    }

    #[test]
    fn reversed_hierarchy_is_resolved_iteratively() {
        let nodes = (0..2000u32)
            .map(|i| {
                let mut n = node(u128::from(i) + 1, 1., (i == 0).then_some(product(1)));
                n.parent = (i < 1999).then_some(i + 1);
                n
            })
            .collect();
        let model = ModelAsset::new(nodes).unwrap();
        let b = ModelBounds3d::from_model_with_mesh_bounds(&model, |_| {
            Aabb3d::new(Vec3::ZERO, Vec3::ONE)
        })
        .unwrap();
        assert_eq!(b.min().x, 2000.);
    }

    #[test]
    fn placement_preserves_large_midpoints_and_rejects_underflowed_scales() {
        let raw =
            ModelBounds3d::new(Aabb3d::new(Vec3::splat(2.0e38), Vec3::splat(2.2e38)).unwrap());
        assert!(raw.center().is_finite());
        let fit = |b, policy| ModelPlacement3d::compute(b, policy, ModelGroundPolicy::CenterOrigin);
        let centered = fit(raw, ModelScalePolicy::Preserve).unwrap();
        assert_eq!(centered.pivot_offset, -raw.center());
        assert!(centered.fitted_bounds.center().is_finite());
        assert_eq!(
            fit(raw, ModelScalePolicy::FitHeight(f32::from_bits(1))),
            Err(ModelPlacementError::InvalidTargetDimension)
        );
        let tiny = ModelBounds3d::new(Aabb3d::new(Vec3::ZERO, Vec3::splat(1e-20)).unwrap());
        assert_eq!(
            fit(tiny, ModelScalePolicy::FitMaxExtent(2e-20))
                .unwrap()
                .uniform_scale,
            2.
        );
    }

    #[test]
    fn exact_bounds_apply_node_morph_before_skin_and_use_mesh_defaults() {
        let mut draw = node(1, -2., Some(product(1)));
        draw.skin = Some(ModelSkin {
            skeleton: product(3),
            joints: vec![1],
        });
        draw.morph_weights = Some(vec![0.75]);
        let model = ModelAsset::new(vec![
            draw,
            node(2, -4., None),
            node(3, 0., Some(product(2))),
        ])
        .unwrap();
        let skeleton = SkeletonAsset::new(vec![SkeletonJoint {
            name: "joint".into(),
            parent: None,
            local_transform: Affine3A::IDENTITY,
            inverse_bind: Affine3A::from_translation(-Vec3::X),
        }])
        .unwrap();
        let mesh = MeshAsset::new(
            vec![Vec3::ZERO, -Vec3::X, Vec3::Y],
            vec![0, 1, 2],
            MeshAttributes {
                skin: Some(vec![
                    VertexSkin {
                        joints: [0; 4],
                        weights: [1., 0., 0., 0.]
                    };
                    3
                ]),
                ..Default::default()
            },
        )
        .unwrap()
        .with_morph_targets(
            vec![MeshMorphTarget {
                positions: Some(MorphDelta3d::Dense(vec![Vec3::Y * 4.; 3])),
                ..Default::default()
            }],
            vec![0.25],
        )
        .unwrap();
        let b = ModelBounds3d::from_model_with_meshes_and_skeletons(
            &model,
            |_| Some(&mesh),
            |_| Some(&skeleton),
        )
        .unwrap();
        assert_eq!(b.min(), Vec3::new(-6., 1., 0.));
        assert_eq!(b.max(), Vec3::new(0., 4., 0.));
        assert!(
            ModelBounds3d::from_model_with_meshes_and_skeletons(&model, |_| Some(&mesh), |_| None)
                .is_none()
        );
    }
}
