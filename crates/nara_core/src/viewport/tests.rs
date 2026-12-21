use std::f32::consts::{FRAC_PI_2, FRAC_PI_3, FRAC_PI_4};

use crate::{
    Vec4,
    camera::rh::proj::directx::{orthographic, perspective_infinite_reverse},
};

use super::*;

fn perspective(fov: f32, near: f32, far: f32) -> Mat4 {
    let mut projection = perspective_infinite_reverse(fov, 1.0, near);
    projection.z_axis.z = near / (far - near);
    projection.w_axis.z = far * projection.z_axis.z;
    projection
}

fn assert_depth(mapping: ViewMapping3d, point: Vec3, clip: Vec2, depth: f32) {
    let projected = mapping.project(point).unwrap();
    assert!(
        projected.abs_diff_eq(clip.extend(depth), 1e-5),
        "expected NDC ({clip}, {depth}), got {projected}"
    );
}

#[test]
fn perspective_ray_range_supports_finite_and_infinite_far_planes() {
    let clip = Vec2::new(0.25, -0.5);
    let forward = clip.extend(-1.0);
    let finite = ViewMapping3d::new(perspective(FRAC_PI_2, 1.0, 9.0)).unwrap();
    let infinite = ViewMapping3d::new(perspective_infinite_reverse(FRAC_PI_2, 1.0, 1.0)).unwrap();
    for mapping in [finite, infinite] {
        let (ray, end) = mapping.ray_range(clip).unwrap();
        assert!(ray.origin().abs_diff_eq(forward, 1e-6));
        assert!(ray.direction().abs_diff_eq(forward.normalize(), 1e-6));
        assert_depth(mapping, ray.origin(), clip, 1.0);
        if let Some(distance) = end {
            assert_eq!(mapping, finite);
            assert!((distance - 8.0 * forward.length()).abs() < 1e-5);
            assert_depth(mapping, ray.point_at(distance), clip, 0.0);
            assert!(mapping.project(ray.point_at(distance + 1.0)).unwrap().z < 0.0);
        } else {
            assert_eq!(mapping, infinite);
            assert_depth(mapping, ray.point_at(3.0 * forward.length()), clip, 0.25);
        }
    }
}

#[test]
fn orthographic_ray_range_preserves_parallel_rays_and_world_distances() {
    let projection = orthographic(-4.0, 4.0, -2.0, 2.0, 7.0, 1.0);
    let eye = Vec3::new(5.0, -2.0, 4.0);
    let mapping = ViewMapping3d::from_camera(Mat4::from_translation(eye), projection).unwrap();
    for clip in [Vec2::ZERO, Vec2::new(-0.5, 0.5)] {
        let (ray, end) = mapping.ray_range(clip).unwrap();
        let start = eye + (clip * Vec2::new(4.0, 2.0)).extend(-1.0);
        assert!(ray.origin().abs_diff_eq(start, 1e-6));
        assert_eq!(ray.direction(), Vec3::NEG_Z);
        assert!((end.unwrap() - 6.0).abs() < 1e-6);
        assert_depth(mapping, ray.origin(), clip, 1.0);
        assert_depth(mapping, ray.point_at(end.unwrap()), clip, 0.0);
    }

    let eye = Vec3::Z * 67_108_864.0;
    let projection = orthographic(-1.0, 1.0, -1.0, 1.0, 1.0, 0.0);
    let mapping = ViewMapping3d::from_camera(Mat4::from_translation(eye), projection).unwrap();
    let (ray, end) = mapping.ray_range(Vec2::ZERO).unwrap();
    assert_eq!(ray.origin(), eye);
    assert_eq!(ray.direction(), Vec3::NEG_Z);
    assert_eq!(end, Some(1.0));
}

#[test]
fn mirrored_camera_ray_range_preserves_reflection_and_forward_direction() {
    let eye = Vec3::new(2.0, 3.0, 4.0);
    let mirrored = Mat4::from_translation(eye) * Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    assert!(mirrored.determinant() < 0.0);
    let mapping = ViewMapping3d::from_camera(mirrored, perspective(FRAC_PI_2, 1.0, 9.0)).unwrap();
    let clip = Vec2::new(0.5, 0.25);
    let forward = Vec3::new(-0.5, 0.25, -1.0);
    let (ray, distance) = mapping.ray_range(clip).unwrap();
    assert!(ray.origin().abs_diff_eq(eye + forward, 1e-6));
    assert!(ray.direction().abs_diff_eq(forward.normalize(), 1e-6));
    assert!((distance.unwrap() - 8.0 * forward.length()).abs() < 1e-5);
    assert_depth(mapping, ray.origin(), clip, 1.0);
    assert_depth(mapping, ray.point_at(distance.unwrap()), clip, 0.0);
}

#[test]
fn oblique_water_reflection_keeps_visible_rays_with_far_endpoints_behind_the_eye() {
    // Reflect a downward-looking camera across y = 0. Flip camera X to retain handedness,
    // and anchor the oblique depth row at the original opposite far corner.
    let camera = Mat4::from_translation(Vec3::Y * 2.0) * Mat4::from_rotation_x(-FRAC_PI_4);
    let reflected = Mat4::from_scale(Vec3::new(1.0, -1.0, 1.0))
        * camera
        * Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
    let water_plane = reflected.transpose() * Vec4::Y;
    let mut projection = perspective(FRAC_PI_3, 0.25, 4.0);
    let clip_plane = projection.inverse().transpose() * water_plane;
    let far_corner = Vec4::new(clip_plane.x.signum(), clip_plane.y.signum(), 0.0, 1.0);
    let depth_row = projection.row(3) - water_plane / clip_plane.dot(far_corner);
    projection.x_axis.z = depth_row.x;
    projection.y_axis.z = depth_row.y;
    projection.z_axis.z = depth_row.z;
    projection.w_axis.z = depth_row.w;
    let mapping = ViewMapping3d::from_camera(reflected, projection).unwrap();

    let edge = Vec2::new(0.0, 0.5);
    let naive_far = mapping.clip_to_world_matrix() * edge.extend(0.0).extend(1.0);
    assert!(naive_far.w < 0.0);
    assert!(
        mapping
            .project(naive_far.truncate() / naive_far.w)
            .is_none()
    );
    let (ray, end) = mapping.ray_range(edge).unwrap();
    assert_eq!(end, None);
    assert!(ray.origin().y.abs() < 1e-5);
    assert_depth(mapping, ray.origin(), edge, 1.0);
    assert!(mapping.project(ray.point_at(-0.5)).unwrap().z > 1.0);
    for distance in [0.5, 1000.0] {
        let point = ray.point_at(distance);
        let ndc = mapping.project(point).unwrap();
        assert!(point.y > 0.0);
        assert!(ndc.truncate().abs_diff_eq(edge, 1e-5));
        assert!((0.0..1.0).contains(&ndc.z));
    }

    let lower_edge = -edge;
    let (ray, end) = mapping.ray_range(lower_edge).unwrap();
    let end = end.unwrap();
    assert_depth(mapping, ray.origin(), lower_edge, 1.0);
    assert_depth(mapping, ray.point_at(end), lower_edge, 0.0);
    assert!(mapping.project(ray.point_at(end + 0.5)).unwrap().z < 0.0);
}

#[test]
fn ray_range_intersects_the_depth_range_only_on_the_positive_w_branch() {
    let mut projection = perspective_infinite_reverse(FRAC_PI_2, 1.0, 1.0);
    projection.w_axis.z = -1.0;
    let empty = ViewMapping3d::new(projection).unwrap();
    assert!(empty.ray_range(Vec2::ZERO).is_none());

    // Along -Z the depth rises from 0 at distance 2 toward 0.5 at infinity.
    projection.z_axis.z = -0.5;
    let mapping = ViewMapping3d::new(projection).unwrap();
    let (ray, end) = mapping.ray_range(Vec2::ZERO).unwrap();
    assert_eq!(ray.origin(), 2.0 * Vec3::NEG_Z);
    assert_eq!(ray.direction(), Vec3::NEG_Z);
    assert_eq!(end, None);
    assert_depth(mapping, ray.point_at(2.0), Vec2::ZERO, 0.25);
    assert!(mapping.ray_range(Vec2::NAN).is_none());
}
