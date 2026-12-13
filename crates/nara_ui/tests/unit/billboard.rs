use nara_core::{Quat, camera::rh::proj::directx};

use super::*;

#[test]
fn perspective_billboards_use_the_captured_eye_and_roll() {
    let eye = Vec3::new(4.0, 4.0, 3.0);
    let roll = Quat::from_rotation_z(0.4);
    let camera = Mat4::from_rotation_translation(roll, eye);
    let projection = directx::perspective_infinite_reverse(1.0, 1.0, 0.1);
    let authored =
        Mat4::from_scale_rotation_translation(Vec3::new(2.0, 3.0, 1.0), Quat::IDENTITY, Vec3::X);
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
