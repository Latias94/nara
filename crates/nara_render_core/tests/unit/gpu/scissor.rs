use super::*;
use nara_core::{Aabb3d, Mat4, Vec3, ViewportRect};

#[test]
fn scissor_clips_or_falls_back_at_near_plane() {
    let viewport = ViewportRect::new(3, 9, 100, 80).unwrap();
    let project = |center: Vec3| {
        projected_scissor(
            Mat4::IDENTITY,
            viewport,
            Aabb3d::new(center - Vec3::splat(0.5), center + Vec3::splat(0.5)),
        )
    };
    assert_eq!(project(Vec3::Z * 0.5), ViewportRect::new(28, 29, 50, 40));
    assert_eq!(project(Vec3::X * 3.), None);
    assert_eq!(project(Vec3::Z), Some(viewport));
}
