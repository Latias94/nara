use nara_core::{Affine3A, Vec3};
use nara_ecs::World;
use nara_render_data::CameraPresentationPoses3d;
use nara_scene::spatial::{GlobalTransform, Transform};

#[test]
fn directed_snapshot_is_finite_encapsulated_and_falls_back_to_canonical() {
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let child = world.spawn_empty().id();
    let canonical = GlobalTransform::from_transform(Transform::from_xyz(100.0, 0.0, 0.0));
    let directed = Affine3A::from_translation(Vec3::X * 20.0);
    let invalid = Affine3A::from_translation(Vec3::NAN);
    let mut poses = CameraPresentationPoses3d::default();
    assert_eq!(poses.resolve(child, &canonical), canonical.affine());
    poses.insert_director(camera, directed);
    poses.insert_director(child, invalid);
    assert_eq!(poses.director_entities().collect::<Vec<_>>(), [camera]);
    assert_eq!(poses.get_director(camera), Some(directed));
    poses.insert_pose(child, directed);
    poses.insert_pose(camera, invalid);
    assert!(poses.contains_pose(child));
    assert!(!poses.contains_pose(camera));
    assert_eq!(poses.get(child), Some(directed));
    assert_eq!(poses.resolve(child, &canonical), directed);
    poses.clear_poses();
    poses.clear_directors();
    assert!(poses.is_empty());
    assert_eq!(poses.director_entities().count(), 0);
    assert_eq!(poses.resolve(child, &canonical), canonical.affine());
}
