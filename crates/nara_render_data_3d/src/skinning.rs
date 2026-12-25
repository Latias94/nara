//! Conservative skinning bounds and affine winding classification.
use std::ops::Range;

use nara_asset::model::VertexSkin;
use nara_core::{Aabb3d, Affine3A, Mat3, Mat4};

#[cfg(feature = "model-scene")]
pub fn write_presentation_palette(
    binding: &nara_animation::MeshSkin3d,
    world: &nara_ecs::World,
    mesh_from_world: Mat4,
    matrices: &mut Vec<Mat4>,
) {
    let Some(poses) = world.get_resource::<nara_render_data::CameraPresentationPoses>() else {
        binding.write_palette(world, mesh_from_world, matrices);
        return;
    };
    matrices.clear();
    if !mesh_from_world.is_finite() {
        return;
    }
    matrices.reserve(binding.joints().len());
    for (&entity, joint) in binding.joints().iter().zip(binding.skeleton().joints()) {
        let Some(global) = world.get::<nara_scene::spatial::GlobalTransform>(entity) else {
            matrices.clear();
            return;
        };
        let skin = mesh_from_world
            * Mat4::from(poses.resolve(entity, global))
            * Mat4::from(joint.inverse_bind);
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
