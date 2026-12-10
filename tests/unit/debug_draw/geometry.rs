use super::*;

#[test]
fn capsule_profile_joins_cap_ends_with_parallel_sides() {
    let mut sides = Vec::new();
    outline(capsule_profile(3.0, 2.0), |from, to| {
        if (from.y - to.y).abs() > 3.0 {
            sides.push((from, to));
        }
    });
    assert_eq!(sides.len(), 2);
    for ((from, to), (x, y)) in sides.into_iter().zip([(-2.0, 3.0), (2.0, -3.0)]) {
        assert!(from.abs_diff_eq(Vec2::new(x, y), 1e-5));
        assert!(to.abs_diff_eq(Vec2::new(x, -y), 1e-5));
    }
}

#[cfg(feature = "physics-3d")]
#[test]
fn compound_box_edges_follow_the_collider_and_local_poses() {
    let turn = Quat::from_rotation_z(std::f32::consts::FRAC_PI_2);
    let pose = compound_part_pose(
        PhysicsPose3d::new(Vec3::Z, turn),
        PhysicsPose3d::new(Vec3::X, turn),
    );
    let [from, to, ..] = box_corners_3d(Vec3::NEG_ONE, Vec3::ONE, |point| {
        pose.translation + pose.rotation * point
    });
    assert!(from.abs_diff_eq(Vec3::new(1.0, 2.0, 0.0), 1e-5));
    assert!(to.abs_diff_eq(Vec3::new(-1.0, 2.0, 0.0), 1e-5));
}
