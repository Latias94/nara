//! Build world-space debug overlays from scene data.

use std::f32::consts::{FRAC_PI_2, PI, TAU};

use nara_core::{Affine3A, Color, Mat4, Vec3};

use crate::OverlayStroke;

use super::{DepthMode3d, OverlayPrimitive3d};

mod colliders;
mod physics;
mod scene;

pub use colliders::{ColliderOverlay3d, collider_3d_primitives};
pub use physics::{
    CharacterClearanceOverlay3d, ClearanceBlockKind3d, DoorwayCalloutOverlay3d, JointOverlay3d,
    character_clearance_3d_primitives, doorway_callout_3d_primitives, joint_3d_primitives,
};
pub use scene::{
    BoneOverlay3d, LightOverlay3d, NavMeshOverlay3d, camera_frustum_3d_primitives,
    light_3d_primitives, navmesh_3d_primitives, skeleton_3d_primitives,
};

const AXES: [Vec3; 3] = [Vec3::X, Vec3::Y, Vec3::Z];
const RADIAL_AXES: [Vec3; 4] = [Vec3::X, Vec3::Z, Vec3::NEG_X, Vec3::NEG_Z];
const RING_SEGMENTS: usize = 64;
const CAP_SEGMENTS: usize = RING_SEGMENTS / 2;

fn box_wire(
    min: Vec3,
    max: Vec3,
    transform: Mat4,
    stroke: OverlayStroke,
    depth: DepthMode3d,
) -> Option<OverlayPrimitive3d> {
    for x in [min.x, max.x] {
        for y in [min.y, max.y] {
            for z in [min.z, max.z] {
                let point = transform * Vec3::new(x, y, z).extend(1.0);
                if !point.is_finite() || point.w <= 0.0 || !(point.truncate() / point.w).is_finite()
                {
                    return None;
                }
            }
        }
    }
    Some(OverlayPrimitive3d::BoxWire {
        min,
        max,
        transform,
        stroke,
        depth,
    })
}

fn push_line(
    output: &mut Vec<OverlayPrimitive3d>,
    from: Vec3,
    to: Vec3,
    stroke: OverlayStroke,
    depth: DepthMode3d,
) {
    if from.is_finite() && to.is_finite() && from != to {
        output.push(OverlayPrimitive3d::Line {
            from,
            to,
            stroke,
            depth,
        });
    }
}

fn push_ring(
    output: &mut Vec<OverlayPrimitive3d>,
    center: Vec3,
    normal: Vec3,
    radius: f32,
    stroke: OverlayStroke,
    depth: DepthMode3d,
) {
    if positive_finite(radius)
        && valid_stroke(stroke)
        && (center.abs() + Vec3::splat(radius)).is_finite()
    {
        output.push(OverlayPrimitive3d::Ring {
            center,
            normal,
            radius,
            stroke,
            depth,
        });
    }
}

fn push_cross(
    output: &mut Vec<OverlayPrimitive3d>,
    center: Vec3,
    half_extent: f32,
    stroke: OverlayStroke,
    depth: DepthMode3d,
) {
    for axis in AXES {
        let offset = axis * half_extent;
        push_line(output, center - offset, center + offset, stroke, depth);
    }
}

fn positive_finite(value: f32) -> bool {
    value > 0.0 && value.is_finite()
}

fn normalized(vector: Vec3) -> Option<Vec3> {
    Some(vector.as_dvec3().try_normalize()?.as_vec3())
}

fn valid_color(Color { r, g, b, a }: Color) -> bool {
    a > 0.0 && [r, g, b, a].into_iter().all(f32::is_finite)
}

fn valid_stroke(stroke: OverlayStroke) -> bool {
    positive_finite(stroke.width_px) && valid_color(stroke.color)
}

fn finite_depth(depth: DepthMode3d) -> DepthMode3d {
    match depth {
        DepthMode3d::DepthDimmed {
            occluded_alpha_scale,
        } if !occluded_alpha_scale.is_finite() => DepthMode3d::DepthTested,
        _ => depth,
    }
}

#[cfg(test)]
mod tests;
