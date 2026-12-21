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
        let pose = BillboardCamera::from_mapping(mapping, Some(&GlobalTransform::IDENTITY));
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

#[test]
fn billboards_preserve_reflection_and_shear_by_rotating_the_affine() {
    let eye = Vec3::new(4.0, 4.0, 3.0);
    let mapping = ViewMapping3d::from_camera(
        Mat4::from_translation(eye),
        directx::perspective_infinite_reverse(1.0, 1.0, 0.1),
    )
    .unwrap();
    let camera = BillboardCamera::from_mapping(mapping, None);
    let reflected = Mat4::from_scale_rotation_translation(
        Vec3::new(-2.0, 3.0, 1.0),
        Quat::from_rotation_y(0.7),
        Vec3::X,
    );
    let sheared = Mat4::from_cols(
        Vec3::new(2.0, 0.5, 0.0).extend(0.0),
        Vec3::new(1.0, 3.0, 0.0).extend(0.0),
        Vec3::new(0.4, 0.2, 1.5).extend(0.0),
        Vec3::X.extend(1.0),
    );
    for authored in [reflected, sheared, sheared * reflected] {
        for mode in [WorldUiBillboard::Spherical, WorldUiBillboard::CylindricalY] {
            let facing = billboard_transform(authored, mode, camera);
            assert_eq!(facing.w_axis, authored.w_axis);
            assert!((facing.determinant() - authored.determinant()).abs() < 1e-4);
            let before = Mat3::from_mat4(authored);
            let after = Mat3::from_mat4(facing);
            assert!((before.transpose() * before).abs_diff_eq(after.transpose() * after, 1e-4));
            let mut back = eye - authored.w_axis.truncate();
            if mode == WorldUiBillboard::CylindricalY {
                back.y = 0.0;
            }
            let winding = authored.determinant().signum();
            assert!(
                world_panel_normal(facing)
                    .unwrap()
                    .abs_diff_eq(back.normalize() * winding, 1e-5)
            );
        }
    }
    let facing = billboard_transform(reflected, WorldUiBillboard::Spherical, camera);
    let right = Vec3::Y.cross((eye - Vec3::X).normalize()).normalize();
    assert!(facing.x_axis.truncate().abs_diff_eq(-2.0 * right, 1e-5));
}

#[test]
fn billboards_never_inflate_collapsed_or_nonfinite_panels() {
    let mapping = ViewMapping3d::from_camera(
        Mat4::from_translation(Vec3::Z * 4.0),
        directx::perspective_infinite_reverse(1.0, 1.0, 0.1),
    )
    .unwrap();
    let camera = BillboardCamera::from_mapping(mapping, None);
    let collinear = Mat4::from_scale(Vec3::new(1.0, 0.0, 1.0))
        * Mat4::from_rotation_z(std::f32::consts::FRAC_PI_4);
    assert!(collinear.x_axis.length() > 0.0 && collinear.y_axis.length() > 0.0);
    for authored in [
        collinear,
        Mat4::from_scale(Vec3::new(0.0, 1.0, 1.0)),
        Mat4::from_translation(Vec3::new(f32::NAN, 0.0, 0.0)),
        Mat4::from_scale(Vec3::new(1.0, 1.0, f32::INFINITY)),
    ] {
        for mode in [WorldUiBillboard::Spherical, WorldUiBillboard::CylindricalY] {
            let facing = billboard_transform(authored, mode, camera);
            assert_eq!(
                facing.to_cols_array().map(f32::to_bits),
                authored.to_cols_array().map(f32::to_bits)
            );
            assert!(world_panel_normal(facing).is_none());
        }
    }
}
