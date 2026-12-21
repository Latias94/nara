use nara_core::{Mat3, Mat4, Vec2, Vec3, Vec4};
use nara_render_core::ViewMapping3d;
use nara_scene::spatial::GlobalTransform;

use super::WorldUiBillboard;
use crate::surface::world_panel_normal;

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct BillboardCamera {
    facing: CameraFacing,
    up: Vec3,
}

#[derive(Clone, Copy, PartialEq)]
enum CameraFacing {
    Eye(Vec3),
    Parallel(Vec3),
}

impl BillboardCamera {
    pub(crate) fn from_mapping(
        mapping: ViewMapping3d,
        fallback: Option<&GlobalTransform>,
    ) -> Option<Self> {
        let clip_to_world = mapping.clip_to_world_matrix();
        let facing = if mapping.world_to_clip_matrix().row(3).truncate() == Vec3::ZERO {
            CameraFacing::Parallel(
                mapping
                    .ray(Vec2::ZERO)
                    .map(|ray| -ray.direction())
                    .or_else(|| fallback.and_then(|camera| camera.back().try_normalize()))?,
            )
        } else {
            // A perspective eye maps to the homogeneous clip point (0, 0, 1, 0).
            let origin = clip_to_world.z_axis;
            let eye = origin.truncate() / origin.w;
            CameraFacing::Eye(
                mapping
                    .camera_world_position()
                    .or_else(|| eye.is_finite().then_some(eye))
                    .or_else(|| {
                        fallback
                            .map(GlobalTransform::translation)
                            .filter(|eye| eye.is_finite())
                    })?,
            )
        };
        let up = mapping
            .world_to_view_normal_matrix()
            .and_then(|normal| normal.row(1).try_normalize())
            .or_else(|| {
                // Derive world-space screen up from the near plane's homogeneous coordinates.
                let center = clip_to_world.z_axis + clip_to_world.w_axis;
                let y = clip_to_world.y_axis;
                (y.truncate() * center.w - center.truncate() * y.w).try_normalize()
            })
            .or_else(|| fallback.and_then(|camera| camera.up().try_normalize()))
            .unwrap_or(Vec3::Y);
        Some(Self { facing, up })
    }
}

pub(crate) fn billboard_transform(
    transform: Mat4,
    billboard: WorldUiBillboard,
    camera: Option<BillboardCamera>,
) -> Mat4 {
    let Some(camera) = camera.filter(|_| billboard != WorldUiBillboard::None) else {
        return transform;
    };
    let Some(mut panel_back) = world_panel_normal(transform) else {
        return transform;
    };
    if panel_back
        .as_dvec3()
        .dot(transform.z_axis.truncate().as_dvec3())
        < 0.0
    {
        panel_back = -panel_back;
    }
    let panel_up = transform.y_axis.truncate().as_dvec3().normalize().as_vec3();
    let panel_frame = Mat3::from_cols(panel_up.cross(panel_back), panel_up, panel_back);

    let position = transform.w_axis.truncate();
    let mut back = match camera.facing {
        CameraFacing::Eye(eye) => eye - position,
        CameraFacing::Parallel(back) => back,
    };
    let mut up = camera.up;
    if billboard == WorldUiBillboard::CylindricalY {
        back.y = 0.0;
        up = Vec3::Y;
    }
    let Some(back) = back.try_normalize() else {
        return transform;
    };
    let (right, up) = up.cross(back).try_normalize().map_or_else(
        || back.any_orthonormal_pair(),
        |right| (right, back.cross(right)),
    );
    let camera_frame = Mat3::from_cols(right, up, back);
    let rotation = (camera_frame * panel_frame.transpose()).as_dmat3();
    let rotate = |axis: Vec4| {
        (rotation * axis.truncate().as_dvec3())
            .as_vec3()
            .extend(axis.w)
    };
    Mat4::from_cols(
        rotate(transform.x_axis),
        rotate(transform.y_axis),
        rotate(transform.z_axis),
        transform.w_axis,
    )
}

#[cfg(test)]
#[path = "../../tests/unit/billboard.rs"]
mod tests;
