use super::super::{
    MeshRay, Surface, cast_mesh,
    multi::{COUNTERS, Counters},
};
use super::*;
use nara_asset::model::{MeshMorphTarget, MorphDelta3d, VertexSkin};
use nara_core::{Aabb3d, Mat4};
use nara_render_data_3d::SkinnedMesh;
use nara_scene::spatial::MorphWeights3d;

fn measured(world: &mut World, ray: Ray3d, max: f32) -> (Option<RayPickHit3d>, Counters) {
    COUNTERS.take();
    let hit = cast(world, ray, max);
    (hit, COUNTERS.take())
}

fn brute_force(world: &World, host: Entity, ray: Ray3d, max: f32) -> Option<RayPickHit3d> {
    let multi = world.get::<MultiMesh3d>(host).unwrap();
    let mesh = multi.mesh.inline_asset().unwrap();
    let parent = world.get::<GlobalTransform>(host).unwrap().affine();
    multi
        .visible_instances()
        .iter()
        .enumerate()
        .filter_map(|(index, instance)| {
            let mut hit = cast_mesh(
                Candidate {
                    entity: host,
                    mesh,
                    surface: Surface::Triangles { double_sided: true },
                    transform: parent * instance.transform,
                },
                None,
                MeshRay::direct(ray),
                max,
            )?;
            hit.instance_index = Some(index);
            hit.instance_revision = Some(multi.instances.revision());
            Some(hit)
        })
        .min_by(|a, b| {
            a.distance
                .total_cmp(&b.distance)
                .then(a.instance_index.cmp(&b.instance_index))
        })
}

#[test]
fn multimesh_50k_rejects_host_and_matches_linear_scan_with_one_chunk() {
    let mut world = World::new();
    let target = 31_337;
    let records: Vec<_> = (0..50_000)
        .map(|i| MultiMesh3dInstance {
            transform: Affine3A::from_scale_rotation_translation(
                Vec3::new(-0.5, 2.0, -4.0),
                Quat::IDENTITY,
                Vec3::new((i as f32 - target as f32) * 4.0, 0.0, 8.0),
            ),
            ..Default::default()
        })
        .collect();
    let multi = MultiMesh3d::new(plane().0, MultiMesh3dInstances::new(records).unwrap());
    let host = world
        .spawn((
            multi,
            Transform::from_xyz(1.0, 2.0, 3.0).with_scale(Vec3::new(-2.0, 3.0, 0.5)),
            Pickable3d::Triangles,
        ))
        .id();
    propagate(&mut world);
    let outside = forward(Vec3::Y * 100.0);
    let (miss, cold) = measured(&mut world, outside, 10.0);
    assert_eq!(miss, None);
    assert_eq!((cold.builds, cold.chunks, cold.candidates), (1, 0, 0));
    let (miss, warm) = measured(&mut world, outside, 10.0);
    assert_eq!(miss, None);
    assert_eq!((warm.builds, warm.chunks, warm.candidates), (0, 0, 0));
    let ray = forward(Vec3::new(1.0, 2.0, 0.0));
    for (ray, limit) in [(ray, 6.0), (forward(ray.origin() + Vec3::Z * 8.0), 10.0)] {
        let (miss, stats) = measured(&mut world, ray, limit);
        assert_eq!(miss, None);
        assert_eq!((stats.chunks, stats.candidates), (0, 0));
    }
    let (hit, sparse) = measured(&mut world, ray, 7.0);
    assert_eq!(
        (sparse.builds, sparse.chunks, sparse.candidates),
        (0, 782, 64)
    );
    let reference = brute_force(&world, host, ray, 7.0);
    assert_eq!(hit, reference);
    let hit = hit.unwrap();
    assert_eq!(
        (hit.entity, hit.instance_index, hit.distance, hit.normal),
        (host, Some(target), 7.0, Vec3::NEG_Z)
    );
    eprintln!(
        "50k cold miss {cold:?}, warm miss {warm:?}, sparse {sparse:?}, hit {hit:?}, linear {reference:?}"
    );

    place(&mut world, &plane(), Pickable3d::Triangles, 2.0);
    propagate(&mut world);
    let (near, stats) = measured(&mut world, forward(Vec3::ZERO), 10.0);
    assert_eq!(near.unwrap().distance, 2.0);
    assert_eq!((stats.chunks, stats.candidates), (0, 0));
}

#[test]
fn multimesh_prefix_edit_bounds_layers_and_equal_instance_ties() {
    let mut world = World::new();
    let instance = |x| MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::new(x, 0.0, 3.0)),
        ..Default::default()
    };
    let mut records = vec![instance(8.0); 130];
    records[65] = instance(0.0);
    records[129] = instance(0.0);
    let multi = MultiMesh3d::new(plane().0, MultiMesh3dInstances::new(records).unwrap())
        .with_visible_count(65)
        .with_layer_mask(RenderLayers::layer(2));
    let host = world.spawn((multi, Pickable3d::Bounds)).id();
    propagate(&mut world);
    let ray = forward(Vec3::ZERO);
    let (miss, stats) = measured(&mut world, ray, 4.0);
    assert!(miss.is_none());
    assert_eq!(stats.candidates, 0);
    world.get_mut::<MultiMesh3d>(host).unwrap().visible_count = Some(66);
    let (hit, stats) = measured(&mut world, ray, 3.0);
    assert_eq!(hit.unwrap().instance_index, Some(65));
    assert_eq!(stats.candidates, 2);
    world.get_mut::<MultiMesh3d>(host).unwrap().visible_count = None;
    let layered = |world: &mut World| {
        SystemState::<MeshPicker>::new(world)
            .get(world)
            .unwrap()
            .cast(ray, 3.0, Some(RenderLayers::DEFAULT), None)
    };
    assert!(layered(&mut world).is_none());
    world.entity_mut(host).insert(RenderLayers::DEFAULT);
    assert_eq!(layered(&mut world).unwrap().instance_index, Some(65));
    world
        .get_mut::<MultiMesh3d>(host)
        .unwrap()
        .instances
        .set_range(65, &[instance(8.0)])
        .unwrap();
    let (hit, stats) = measured(&mut world, ray, 3.0);
    assert_eq!(hit.unwrap().instance_index, Some(129));
    assert_eq!((stats.builds, stats.candidates), (1, 2));
    world
        .get_mut::<MultiMesh3d>(host)
        .unwrap()
        .instances
        .set_range(0, &[instance(0.0)])
        .unwrap();
    assert_eq!(cast(&mut world, ray, 3.0).unwrap().instance_index, Some(0));
    world.get_mut::<MultiMesh3d>(host).unwrap().mesh =
        Mesh3d::from_mesh(test_cuboid(Vec3::splat(6.0))).0;
    assert_eq!(
        cast(&mut world, forward(Vec3::X * 2.5), 3.0)
            .unwrap()
            .instance_index,
        Some(0)
    );
}

#[test]
fn multimesh_expands_pose_displacement_and_authored_bounds_without_changing_bind_hits() {
    let mut world = World::new();
    let mesh = MeshAsset::new(
        vec![Vec3::NEG_ONE, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        MeshAttributes {
            skin: Some(vec![
                VertexSkin {
                    joints: [0; 4],
                    weights: [1., 0., 0., 0.]
                };
                3
            ]),
            ..Default::default()
        },
    )
    .unwrap()
    .with_morph_targets(
        vec![MeshMorphTarget {
            positions: Some(MorphDelta3d::Sparse {
                indices: vec![1],
                values: vec![Vec3::X * 2.],
            }),
            ..Default::default()
        }],
        vec![0.],
    )
    .unwrap();
    let record = MultiMesh3dInstance {
        bounds: Aabb3d::new(Vec3::Y * 5., Vec3::Y * 6.),
        ..Default::default()
    };
    let multi = MultiMesh3d::from_mesh(mesh, MultiMesh3dInstances::new([record]).unwrap());
    let host = world.spawn((multi, Pickable3d::Bounds)).id();
    propagate(&mut world);
    let (_, cold) = measured(&mut world, forward(Vec3::NEG_Z * 3.), 10.);
    assert_eq!((cold.builds, cold.morph_scans), (1, 1));
    let candidates = |world: &mut World, offset| {
        let (hit, stats) = measured(world, forward(offset - Vec3::Z * 3.), 10.);
        assert_eq!(hit, None);
        assert_eq!((stats.builds, stats.morph_scans), (0, 0));
        stats.candidates
    };
    assert_eq!(candidates(&mut world, Vec3::Y * 5.), 1);
    assert_eq!(candidates(&mut world, Vec3::X * 4.), 0);
    world
        .entity_mut(host)
        .insert(MorphWeights3d { weights: vec![-2.] });
    assert_eq!(candidates(&mut world, Vec3::NEG_X * 4.), 1);
    assert_eq!(candidates(&mut world, Vec3::NEG_X * 6.), 0);
    world
        .get_mut::<MultiMesh3d>(host)
        .unwrap()
        .displacement_margin = 1.5;
    assert_eq!(candidates(&mut world, Vec3::NEG_X * 6.), 1);
    world
        .entity_mut(host)
        .insert(SkinnedMesh::new(vec![Mat4::from_translation(Vec3::Y * -10.)]).unwrap());
    assert_eq!(candidates(&mut world, Vec3::NEG_Y * 10.), 1);
    assert_eq!(
        cast(&mut world, forward(Vec3::NEG_Z * 3.), 10.)
            .unwrap()
            .distance,
        2.
    );
}

#[test]
fn multimesh_same_bind_pose_reloads_morph_extents_and_reuses_local_chunks() {
    let mut world = World::new();
    let handle = allocate_anonymous_handle().unwrap();
    let mut assets = Assets::default();
    let base = plane().0.inline_asset().unwrap().as_ref().clone();
    let morph = |distance| {
        base.clone()
            .with_morph_targets(
                vec![MeshMorphTarget {
                    positions: Some(MorphDelta3d::Dense(vec![Vec3::X * distance; 3])),
                    ..Default::default()
                }],
                vec![1.0],
            )
            .unwrap()
    };
    assets.insert(handle, morph(1.0));
    world.insert_resource(assets);
    let record = MultiMesh3dInstance {
        transform: Affine3A::from_scale_rotation_translation(
            Vec3::new(-2., 0.5, 1.),
            Quat::from_rotation_z(std::f32::consts::FRAC_PI_2),
            Vec3::Z,
        ),
        ..Default::default()
    };
    let multi = MultiMesh3d::new(handle, MultiMesh3dInstances::new([record]).unwrap());
    let host = world.spawn((multi, Pickable3d::Triangles)).id();
    propagate(&mut world);
    let ray = forward(Vec3::Y * 8.0);
    let (_, before) = measured(&mut world, ray, 3.0);
    assert_eq!(
        (before.builds, before.morph_scans, before.candidates),
        (1, 1, 0)
    );
    world
        .resource_mut::<Assets<MeshAsset>>()
        .insert(handle, morph(4.0));
    let (hit, after) = measured(&mut world, ray, 3.0);
    assert_eq!(hit, None);
    assert_eq!(
        (after.builds, after.morph_scans, after.candidates),
        (0, 1, 1)
    );
    world
        .entity_mut(host)
        .insert(Transform::from_translation(Vec3::Y * 8.0));
    propagate(&mut world);
    let (hit, moved) = measured(&mut world, ray, 3.0);
    assert_eq!(hit.unwrap().instance_index, Some(0));
    assert_eq!(
        (moved.builds, moved.morph_scans, moved.candidates),
        (0, 0, 1)
    );
}

#[test]
fn multimesh_later_chunks_use_the_current_best_and_keep_equal_distance_ties() {
    let mut world = World::new();
    let records = (0..192)
        .map(|i| MultiMesh3dInstance {
            transform: Affine3A::from_translation(
                Vec3::Z * if (64..128).contains(&i) { 8.0 } else { 2.0 },
            ),
            ..Default::default()
        })
        .collect::<Vec<_>>();
    let multi = MultiMesh3d::new(plane().0, MultiMesh3dInstances::new(records).unwrap());
    let host = world.spawn((multi, Pickable3d::Triangles)).id();
    propagate(&mut world);
    let ray = forward(Vec3::ZERO);
    let (hit, stats) = measured(&mut world, ray, 10.0);
    assert_eq!(hit, brute_force(&world, host, ray, 10.0));
    assert_eq!(hit.unwrap().instance_index, Some(0));
    assert_eq!((stats.chunks, stats.candidates), (3, 128));
}

#[test]
fn multimesh_underflow_in_composed_shear_matches_linear_scan() {
    let s = 2.0_f32.powi(-75);
    let y = 2.0_f32.powi(80);
    let mesh = triangle([
        Vec3::new(-1.0, y, 1.0),
        Vec3::new(1.0, y, 1.0),
        Vec3::new(0.0, 2.0 * y, 1.0),
    ]);
    let mut instance = MultiMesh3dInstance::default();
    instance.transform.matrix3.y_axis.x = s;
    let multi = MultiMesh3d::new(mesh.0, MultiMesh3dInstances::new([instance]).unwrap());
    let mut world = World::new();
    let host = world
        .spawn((
            multi,
            Transform::IDENTITY.with_scale(Vec3::new(s, 1.0, 1.0)),
            Pickable3d::Triangles,
        ))
        .id();
    propagate(&mut world);
    let ray = forward(Vec3::new(0.0, 1.5 * y, 0.0));
    let reference = brute_force(&world, host, ray, 1.0).unwrap();
    assert_eq!(
        (reference.instance_index, reference.distance),
        (Some(0), 1.0)
    );
    assert_eq!(cast(&mut world, ray, 1.0), Some(reference));
}

#[test]
fn multimesh_unrepresentable_coarse_bounds_do_not_discard_a_valid_hit() {
    let mut world = World::new();
    let record = MultiMesh3dInstance {
        bounds: Aabb3d::new(Vec3::ZERO, Vec3::splat(f32::MAX)),
        transform: Affine3A::from_scale_rotation_translation(
            Vec3::splat(2.0),
            Quat::IDENTITY,
            Vec3::Z,
        ),
        ..Default::default()
    };
    let multi = MultiMesh3d::new(plane().0, MultiMesh3dInstances::new([record]).unwrap());
    let host = world.spawn((multi, Pickable3d::Triangles)).id();
    propagate(&mut world);
    let ray = forward(Vec3::ZERO);
    let hit = cast(&mut world, ray, 1.0);
    assert_eq!(hit, brute_force(&world, host, ray, 1.0));
    assert_eq!(hit.unwrap().instance_index, Some(0));
}

#[test]
fn direct_instance_queries_skip_custom_disabled_and_retired_hosts() {
    use crate::picking3d::{cast_multi_mesh_3d, cast_multi_mesh_occluder_3d};
    #[derive(nara_ecs::Component)]
    struct Hidden;
    let mut world = World::new();
    world.register_disabling_component::<Hidden>();
    let mesh = MultiMesh3d::new(
        plane().0,
        MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap(),
    );
    let host = world
        .spawn((mesh, Pickable3d::Triangles, Transform::IDENTITY))
        .id();
    propagate(&mut world);
    let ray = Ray3d::new(Vec3::Z, Vec3::NEG_Z).unwrap();
    let check = |world: &mut World, expected| {
        assert_eq!(cast(world, ray, 2.).map(|h| h.entity), expected);
        for query in [cast_multi_mesh_3d, cast_multi_mesh_occluder_3d] {
            assert_eq!(
                query(world, host, Affine3A::IDENTITY, ray, 2.).map(|h| h.entity),
                expected
            );
        }
    };
    check(&mut world, Some(host));
    world.entity_mut(host).insert(Hidden);
    check(&mut world, None);
    world.despawn(host);
    check(&mut world, None);
}
