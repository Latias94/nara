//! Presentation poses, conservative skinning bounds and affine winding classification.
use std::ops::Range;

use nara_asset::model::VertexSkin;
use nara_core::{Aabb3d, Affine3A, Mat3, Mat4};

#[cfg(feature = "model-scene")]
use {
    nara_animation::{MeshSkin3d, SkinPoseBuffer3d},
    nara_ecs::{Entity, World},
    nara_render_data::CameraPresentationPoses,
    nara_scene::spatial::GlobalTransform,
};

/// A model may host its animation player on a node inside the evaluated hierarchy.
#[cfg(feature = "model-scene")]
#[derive(nara_ecs::Component)]
pub(crate) struct ModelPoseRoot(pub Entity);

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
        poses.and_then(|poses| poses.get(entity)).or_else(|| {
            world
                .get::<GlobalTransform>(entity)
                .map(GlobalTransform::affine)
        })
    };
    let flat = binding.pose_owner().or(mesh_entity).and_then(|owner| {
        let buffer = world.get::<SkinPoseBuffer3d>(owner)?;
        if buffer.is_full_ecs_sync() {
            return None;
        }
        let root = world
            .get::<ModelPoseRoot>(owner)
            .map_or(owner, |root| root.0);
        if !binding.compute_world_transforms_into(buffer, resolve(root)?, model_scratch, resolve) {
            return None;
        }
        binding.compiled_layout()
    });
    move |slot| match flat {
        Some(layout) => model_scratch
            .get(layout.palette_to_dfs(slot)?.index())
            .copied(),
        None => {
            let entity = *binding.joints().get(slot)?;
            // Full ECS skins withdraw the palette on despawn, even with a stale snapshot.
            let global = world.get::<GlobalTransform>(entity)?;
            Some(poses.map_or_else(|| global.affine(), |poses| poses.resolve(entity, global)))
        }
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
