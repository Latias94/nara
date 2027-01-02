//! Presentation poses, conservative skinning bounds and affine winding classification.
use std::ops::Range;

use nara_asset::model::VertexSkin;
use nara_core::{Aabb3d, Affine3A, Mat3, Mat4};

#[cfg(feature = "model-scene")]
use {
    nara_animation::{CompiledSkinLayout, MeshSkin3d, SkinPoseBuffer3d},
    nara_ecs::{Entity, World},
    nara_render_data::CameraPresentationPoses,
    nara_scene::spatial::GlobalTransform,
};

/// A model may host its animation player on a node inside the evaluated hierarchy.
#[cfg(feature = "model-scene")]
#[derive(nara_ecs::Component)]
pub(crate) struct ModelPoseRoot(pub Entity);

#[cfg(feature = "model-scene")]
enum JointSource<'a> {
    Flat(&'a CompiledSkinLayout),
    Ecs,
    Withdrawn,
}

/// Resolves palette indices to joint world transforms before inverse binds. Evaluates FK once
/// per mesh, even when debug drawing also looks up each joint's parent. Full writeback keeps
/// the completed ECS pose authoritative, including constraints applied after animation.
#[cfg(feature = "model-scene")]
pub fn presentation_joint_worlds<'a>(
    binding: &'a MeshSkin3d,
    world: &'a World,
    mesh_entity: Option<Entity>,
    model_scratch: &'a mut Vec<Affine3A>,
) -> impl Fn(usize) -> Option<Affine3A> + 'a {
    let poses = world.get_resource::<CameraPresentationPoses>();
    let resolve = move |entity| {
        let global = world.get::<GlobalTransform>(entity)?;
        Some(poses.map_or_else(|| global.affine(), |poses| poses.resolve(entity, global)))
    };
    let source = if let Some(owner) = binding.pose_owner().or(mesh_entity)
        && let Some(buffer) = world.get::<SkinPoseBuffer3d>(owner)
        && !buffer.is_full_ecs_sync()
        && let Some(layout) = binding.matching_layout(buffer)
    {
        let root = world
            .get::<ModelPoseRoot>(owner)
            .map_or(owner, |root| root.0);
        if let Some(root_world) = resolve(root)
            && binding.compute_world_transforms_into(buffer, root_world, model_scratch, resolve)
        {
            JointSource::Flat(layout)
        } else {
            // Unsynced joints have no current ECS pose to fall back to.
            JointSource::Withdrawn
        }
    } else {
        JointSource::Ecs
    };
    move |slot| match source {
        JointSource::Flat(layout) => model_scratch
            .get(layout.palette_to_dfs(slot)?.index())
            .copied(),
        JointSource::Ecs => resolve(*binding.joints().get(slot)?),
        JointSource::Withdrawn => None,
    }
}

/// Writes a palette for an explicitly bound skin or an ECS-only skeleton.
#[cfg(feature = "model-scene")]
pub fn write_presentation_palette(
    binding: &MeshSkin3d,
    world: &World,
    mesh_from_world: Mat4,
    matrices: &mut Vec<Mat4>,
) {
    write_presentation_palette_with_scratch(
        binding,
        world,
        None,
        mesh_from_world,
        &mut Vec::new(),
        matrices,
    );
}

/// The inverse must use the presented mesh transform. Pass the host entity to also support
/// local pose buffers on manually spawned meshes with no explicit owner.
#[cfg(feature = "model-scene")]
pub fn write_presentation_palette_with_scratch(
    binding: &MeshSkin3d,
    world: &World,
    mesh_entity: Option<Entity>,
    mesh_from_world: Mat4,
    model_scratch: &mut Vec<Affine3A>,
    matrices: &mut Vec<Mat4>,
) {
    matrices.clear();
    if !mesh_from_world.is_finite() {
        return;
    }
    let joint_world = presentation_joint_worlds(binding, world, mesh_entity, model_scratch);
    matrices.reserve(binding.joints().len());
    for (slot, joint) in binding.skeleton().joints().iter().enumerate() {
        let Some(global) = joint_world(slot) else {
            matrices.clear();
            return;
        };
        let skin = mesh_from_world * Mat4::from(global) * Mat4::from(joint.inverse_bind);
        if !skin.is_finite() {
            matrices.clear();
            return;
        }
        matrices.push(skin);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkinWinding {
    Positive,
    UniformReflection(usize),
    Uncertain,
}

impl SkinWinding {
    pub fn from_palette(palette: &[Mat4], joint_range: impl FnOnce() -> Range<usize>) -> Self {
        let determinant = |pose: Mat4| Mat3::from_mat4(pose).as_dmat3().determinant();
        if palette.iter().all(|&pose| determinant(pose) > 0.0) {
            return Self::Positive;
        }
        let joints = joint_range();
        let first_joint = joints.start;
        if joints.is_empty() || first_joint >= palette.len() {
            return Self::Positive;
        }
        // Reflected joints can blend into a positive determinant. Different translations can
        // also change triangle edges, so require one affine transform for the entire draw.
        if let Some([first, rest @ ..]) = palette.get(joints)
            && determinant(*first) < 0.0
            && rest.iter().all(|pose| pose == first)
        {
            return Self::UniformReflection(first_joint);
        }
        Self::Uncertain
    }
}

pub fn skin_joint_range(skin: &[VertexSkin]) -> Range<usize> {
    let mut first = usize::MAX;
    let mut end = 0;
    for vertex in skin {
        for (joint, weight) in vertex.joints.into_iter().zip(vertex.weights) {
            if weight > 0.0 {
                let joint = usize::from(joint);
                first = first.min(joint);
                end = end.max(joint + 1);
            }
        }
    }
    first.min(end)..end
}

pub fn skinned_bounds(bounds: Aabb3d, model: Affine3A, palette: &[Mat4]) -> Option<Aabb3d> {
    // Normalized nonnegative skin weights keep each vertex inside the union of the joint
    // bounds. Include the bind pose for vertices whose palette entries are unavailable.
    let bind_pose = bounds.transformed(model)?;
    let mut min = bind_pose.min();
    let mut max = bind_pose.max();
    for joint in palette {
        let posed = bounds.transformed(model * Affine3A::from_mat4(*joint))?;
        min = min.min(posed.min());
        max = max.max(posed.max());
    }
    Aabb3d::new(min, max)
}

/// Check the entire affine image of the bind box before using an animation
/// envelope. An inconclusive test (including overflow) takes the exact path.
pub fn animation_palette_bounds(
    bind: Aabb3d,
    palette: &[Mat4],
    envelope: Option<Aabb3d>,
) -> Option<Aabb3d> {
    if let Some(bounds) = envelope
        && bounds.contains(bind.min())
        && bounds.contains(bind.max())
    {
        let min = bind.min();
        let max = bind.max();
        let inside = palette.iter().all(|m| {
            let x = m.x_axis.truncate();
            let y = m.y_axis.truncate();
            let z = m.z_axis.truncate();
            let t = m.w_axis.truncate();
            let lo = (x * min.x).min(x * max.x)
                + (y * min.y).min(y * max.y)
                + (z * min.z).min(z * max.z)
                + t;
            let hi = (x * min.x).max(x * max.x)
                + (y * min.y).max(y * max.y)
                + (z * min.z).max(z * max.z)
                + t;
            // Bound roundoff by the sum of absolute products, including when
            // large terms cancel. Also cover subnormal products and sums.
            let magnitude = min.abs().max(max.abs());
            let error =
                (x.abs() * magnitude.x + y.abs() * magnitude.y + z.abs() * magnitude.z + t.abs())
                    * (16. * f32::EPSILON)
                    + nara_core::Vec3::splat(16. * f32::MIN_POSITIVE);
            bounds.contains(lo - error) && bounds.contains(hi + error)
        });
        if inside {
            return Some(bounds);
        }
    }
    skinned_bounds(bind, Affine3A::IDENTITY, palette)
}

#[cfg(all(test, feature = "model-scene"))]
mod tests {
    use super::*;
    use nara_asset::model::{SkeletonAsset, SkeletonJoint};
    use nara_core::Vec3;
    use std::sync::Arc;

    #[test]
    fn stale_presentation_cannot_supply_a_missing_model_root() {
        let mut world = World::new();
        let root = world.spawn(GlobalTransform::default()).id();
        let owner = world
            .spawn((ModelPoseRoot(root), GlobalTransform::default()))
            .id();
        let joint = world.spawn(GlobalTransform::default()).id();
        let bind = |local_transform| {
            let skeleton = SkeletonAsset::new(vec![SkeletonJoint {
                name: "joint".into(),
                parent: None,
                local_transform,
                inverse_bind: Affine3A::IDENTITY,
            }])
            .unwrap();
            MeshSkin3d::new(Arc::new(skeleton), [joint])
                .unwrap()
                .with_pose_owner(owner)
        };
        let skin = bind(Affine3A::IDENTITY);
        let mut buffer = SkinPoseBuffer3d::from_skin(&skin).unwrap();
        buffer.clear_ecs_sync_joints();
        world.entity_mut(owner).insert(buffer);
        let mut poses = CameraPresentationPoses::default();
        poses.insert_pose(root, Affine3A::from_translation(Vec3::X));
        world.insert_resource(poses);
        let mut palette = Vec::new();
        write_presentation_palette(&skin, &world, Mat4::IDENTITY, &mut palette);
        assert_eq!(palette, [Mat4::from_translation(Vec3::X)]);

        world.despawn(root);
        write_presentation_palette(&skin, &world, Mat4::IDENTITY, &mut palette);
        assert!(palette.is_empty());

        // An unrelated buffer has no authority over this binding, even with a missing root.
        let other = bind(Affine3A::from_translation(Vec3::Y));
        write_presentation_palette(&other, &world, Mat4::IDENTITY, &mut palette);
        assert_eq!(palette, [Mat4::IDENTITY]);
    }
}
