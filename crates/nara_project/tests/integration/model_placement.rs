use nara_asset::model::MeshAsset;
use nara_core::{Quat, Vec3};
use nara_physics3d::stateless::{StaticCollisionScene, mesh_collider};
use nara_render_data_3d::{ModelBounds3d, ModelGroundPolicy, ModelPlacement3d, ModelScalePolicy};
use nara_scene::{
    components::{MeshCollider3d, MeshColliderMode},
    spatial::{ChildOf, GlobalTransform, Transform, propagate_spatial, register_spatial},
};

#[test]
fn grounded_mesh_bounds_match_hierarchy_static_physics_and_offline_queries() {
    let points = (0..8)
        .map(|i| {
            Vec3::new(
                if i & 1 == 0 { -2. } else { 4. },
                if i & 2 == 0 { 1. } else { 5. },
                if i & 4 == 0 { 3. } else { 5. },
            )
        })
        .collect::<Vec<_>>();
    let mesh = MeshAsset::new(
        points,
        vec![
            0, 2, 1, 1, 2, 3, 4, 5, 6, 5, 7, 6, 0, 4, 2, 2, 4, 6, 1, 3, 5, 5, 3, 7, 0, 1, 4, 4, 1,
            5, 2, 6, 3, 3, 6, 7,
        ],
        Default::default(),
    )
    .unwrap();
    let bounds = mesh.bounds();
    let placement = ModelPlacement3d::compute(
        ModelBounds3d::new(bounds),
        ModelScalePolicy::FitHeight(1.8),
        ModelGroundPolicy::AlignMinYToZero,
    )
    .unwrap();
    // The worker has no render dependency. Check its JSON against the canonical placement.
    use nara_project::workflow::probe;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("placed.gltf");
    let doc = serde_json::json!({"asset":{"version":"2.0"},"nodes":[{"translation":[1,1,4],"children":[1]},
        {"mesh":0,"scale":[3,2,1]}],"meshes":[{"primitives":[{"attributes":{"POSITION":0}}]}],
        "accessors":[{"type":"VEC3","count":8,"min":[-1,0,-1],"max":[1,2,1]}]});
    std::fs::write(&path, doc.to_string()).unwrap();
    let report = probe::probe_asset_in_process(&probe::ProbeRequest {
        protocol_version: probe::PROBE_PROTOCOL_VERSION,
        path: path.to_str().unwrap().into(),
        project_root: None,
        limits: Default::default(),
    });
    assert_eq!(
        report.model.as_ref().unwrap().rest_bounds,
        Some([bounds.min().to_array(), bounds.max().to_array()])
    );
    let plan = probe::build_asset_plan(&report, Some(1.8));
    let fitted: probe::ProbePlacementPlan =
        serde_json::from_value(plan["placement"].clone()).unwrap();
    assert_eq!(fitted.uniform_scale, placement.uniform_scale);
    assert_eq!(fitted.pivot_offset, placement.pivot_offset.to_array());
    assert_eq!(fitted.fitted_min, placement.fitted_bounds.min().to_array());
    assert_eq!(fitted.fitted_max, placement.fitted_bounds.max().to_array());
    let anchor = Transform::from_translation(Vec3::new(7., -1., 2.))
        .with_rotation(Quat::from_rotation_y(std::f32::consts::FRAC_PI_2));
    let expected = placement.placed_world_aabb(&anchor).unwrap();
    let mut w = nara_ecs::World::new();
    register_spatial(&mut w);
    let parent = w.spawn(anchor).id();
    let child = w.spawn((ChildOf(parent), placement.local_transform())).id();
    w.run_system_cached(propagate_spatial).unwrap();
    let global = w.get::<GlobalTransform>(child).unwrap().affine();
    let propagated = bounds.transformed(global).unwrap();
    let mut nav = nara_nav_bake::NavBake3dGeometry::default();
    nav.extend_mesh(&mesh, global).unwrap();
    let nav_input = mesh
        .positions()
        .iter()
        .map(|&p| global.transform_point3(p))
        .fold(
            [Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)],
            |[lo, hi], p| [lo.min(p), hi.max(p)],
        );
    assert!(nav_input[0].abs_diff_eq(expected.min(), 1e-4));
    assert!(nav_input[1].abs_diff_eq(expected.max(), 1e-4));
    let collider = mesh_collider(
        &MeshCollider3d {
            mesh: mesh.into(),
            mode: MeshColliderMode::TriMesh,
        },
        placement.placed_transform(&anchor).affine(),
        anchor.rotation,
    )
    .unwrap();
    let aabb = collider.compute_aabb();
    let offline = StaticCollisionScene::new([collider]).unwrap();
    let center = (expected.min() + expected.max()) * 0.5;
    for (sign, want, hierarchy, physics) in [
        (-1., expected.min(), propagated.min(), aabb.mins),
        (1., expected.max(), propagated.max(), aabb.maxs),
    ] {
        for (axis, d) in [Vec3::X, Vec3::Y, Vec3::Z].into_iter().enumerate() {
            let ray = offline
                .cast_ray(center + d * sign * 10., -d * sign, 20., Default::default())
                .unwrap()
                .unwrap();
            for got in [hierarchy[axis], physics[axis], ray.point[axis]] {
                assert!(
                    (got - want[axis]).abs() < 1e-4,
                    "axis {axis}: {got} vs {}",
                    want[axis]
                );
            }
        }
    }
}
