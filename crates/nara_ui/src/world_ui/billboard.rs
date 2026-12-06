use nara_core::{Mat4, Vec2, Vec3};
use nara_render_core::ViewMapping3d;
use nara_scene::spatial::GlobalTransform3d;

use super::WorldUiBillboard;

#[derive(Clone, Copy)]
pub(crate) struct BillboardCamera {
    facing: CameraFacing,
    up: Vec3,
}

#[derive(Clone, Copy)]
enum CameraFacing {
    Eye(Vec3),
    Parallel(Vec3),
}

impl BillboardCamera {
    pub(crate) fn from_mapping(
        mapping: ViewMapping3d,
        fallback: Option<&GlobalTransform3d>,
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
                            .map(GlobalTransform3d::translation)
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
    Mat4::from_cols(
        (right * transform.x_axis.truncate().length()).extend(0.0),
        (up * transform.y_axis.truncate().length()).extend(0.0),
        (back * transform.z_axis.truncate().length()).extend(0.0),
        transform.w_axis,
    )
}

#[cfg(test)]
mod tests {
    use nara_core::{Quat, camera::rh::proj::directx};

    use super::*;

    #[test]
    fn perspective_billboards_use_the_captured_eye_and_roll() {
        let eye = Vec3::new(4.0, 4.0, 3.0);
        let roll = Quat::from_rotation_z(0.4);
        let camera = Mat4::from_rotation_translation(roll, eye);
        let projection = directx::perspective_infinite_reverse(1.0, 1.0, 0.1);
        let authored = Mat4::from_scale_rotation_translation(
            Vec3::new(2.0, 3.0, 1.0),
            Quat::IDENTITY,
            Vec3::X,
        );
        for mapping in [
            ViewMapping3d::from_camera(camera, projection).unwrap(),
            ViewMapping3d::new(projection * camera.inverse()).unwrap(),
        ] {
            let pose = BillboardCamera::from_mapping(mapping, Some(&GlobalTransform3d::IDENTITY));
            let spherical = billboard_transform(authored, WorldUiBillboard::Spherical, pose);
            let back = (eye - Vec3::X).normalize();
            let right = (roll * Vec3::Y).cross(back).normalize();
            assert!(spherical.z_axis.truncate().abs_diff_eq(back, 1e-5));
            assert!(spherical.x_axis.truncate().abs_diff_eq(right * 2.0, 1e-5));
            let cylindrical = billboard_transform(authored, WorldUiBillboard::CylindricalY, pose);
            assert!(
                cylindrical
                    .z_axis
                    .truncate()
                    .abs_diff_eq((Vec3::X + Vec3::Z).normalize(), 1e-5)
            );
            assert!(
                cylindrical
                    .y_axis
                    .truncate()
                    .abs_diff_eq(Vec3::Y * 3.0, 1e-5)
            );
            assert_eq!(spherical.w_axis, authored.w_axis);
            assert_eq!(cylindrical.w_axis, authored.w_axis);
        }
    }

    #[test]
    fn orthographic_billboards_use_a_parallel_facing_direction() {
        let camera = Mat4::from_rotation_translation(Quat::from_rotation_y(0.8), Vec3::Z * 6.0);
        let projection = directx::orthographic(-2.0, 2.0, -2.0, 2.0, 10.0, 0.1);
        let mapping = ViewMapping3d::from_camera(camera, projection).unwrap();
        let pose = BillboardCamera::from_mapping(mapping, None);
        for position in [Vec3::X, Vec3::Y * 2.0] {
            let authored = Mat4::from_translation(position);
            let billboard = billboard_transform(authored, WorldUiBillboard::Spherical, pose);
            assert!(billboard.z_axis.abs_diff_eq(camera.z_axis, 1e-5));
            assert_eq!(billboard.w_axis, authored.w_axis);
            assert_eq!(
                billboard_transform(authored, WorldUiBillboard::None, pose),
                authored
            );
        }
    }
}
