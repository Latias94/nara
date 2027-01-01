use super::*;
use crate::{Mesh3d, MultiMesh3dInstances, StandardMaterial, geometry, gpu::lod::LodViews};
use nara_asset::model::{
    Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, VertexSkin,
};
use nara_core::{Color, Quat};
use nara_ecs::Schedule;
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{Transform, propagate_spatial, register_spatial},
};

fn skinned_unit_mesh() -> Arc<MeshAsset> {
    let base = geometry::cuboid(Vec3::ONE).unwrap();
    let count = base.positions().len();
    Arc::new(
        MeshAsset::new(
            base.positions().to_vec(),
            base.indices().iter().collect::<Vec<u32>>(),
            MeshAttributes {
                normals: base.attributes().normals.clone(),
                skin: Some(vec![
                    VertexSkin {
                        joints: [0, 0, 0, 0],
                        weights: [1.0, 0.0, 0.0, 0.0],
                    };
                    count
                ]),
                ..Default::default()
            },
        )
        .unwrap(),
    )
}

fn propagate(world: &mut World) {
    register_spatial(world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(world);
}

#[test]
fn stock_ao_multimesh_is_automatically_static() {
    for (vertex, instance) in [(true, false), (false, true), (true, true)] {
        let mut world = World::new();
        let mut multi = MultiMesh3d::from_mesh(
            geometry::cuboid(Vec3::ONE).unwrap(),
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap(),
        );
        let material = StandardMaterial::from_color(Color::WHITE)
            .vertex_alpha_as_ao(vertex)
            .instance_custom_x_as_ao(instance);
        multi.material = Some(material.0.clone());
        let entity = world.spawn(multi).id();
        let mut table = InstanceTable::default();
        assert!(table.sync(&world, &LodViews::default()));
        let fp = &table.multi.hosts[&entity].fingerprint;
        assert!(!fp.host.has_custom_shader);
        assert!(table.is_static_multi_host(&fp.host, &fp.mesh, material.0.inline_asset(), false));
    }
}

#[test]
fn static_multimesh_palette_edits_invalidate_cascades() {
    let mut world = World::new();
    let instances = MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap();
    let mut skin = SkinnedMultiMesh3d::new(1).unwrap();
    skin.palettes
        .set_unique_palettes(1, vec![Mat4::IDENTITY], Vec::new())
        .unwrap();
    let host = world
        .spawn((
            MultiMesh3d::from_mesh(skinned_unit_mesh(), instances),
            skin,
            crate::ShadowMobility3d::Static,
        ))
        .id();
    let mut table = InstanceTable::default();
    assert!(table.sync(&world, &LodViews::default()));
    let before = table.static_caster_revision;
    world
        .get_mut::<SkinnedMultiMesh3d>(host)
        .unwrap()
        .palettes
        .set_unique_palettes(1, vec![Mat4::from_translation(Vec3::X)], Vec::new())
        .unwrap();
    table.begin_extraction();
    assert!(table.sync(&world, &LodViews::default()));
    assert_ne!(table.static_caster_revision, before);
}

#[test]
fn lod_layout_generation_ignores_host_transform_material_origin_and_skinned_palette_updates() {
    let mut world = World::new();
    let lod0 = skinned_unit_mesh();
    let lod1 = skinned_unit_mesh();
    let instances = MultiMesh3dInstances::new(vec![
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(-2.0, 0.0, 0.0)),
            ..Default::default()
        },
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(2.0, 0.0, 0.0)),
            ..Default::default()
        },
    ])
    .unwrap();
    let mut skinned = SkinnedMultiMesh3d::new(2).unwrap();
    skinned
        .palettes
        .set_shared_palettes(2, vec![Mat4::IDENTITY; 2], vec![0, 0], Vec::new())
        .unwrap();
    let mat_a = StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.8, 0.2, 0.2),
            ..Default::default()
        })
        .unwrap(),
    ));
    let mat_b = StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.2, 0.8, 0.3),
            ..Default::default()
        })
        .unwrap(),
    ));
    let host = world
        .spawn((
            MultiMesh3d::from_mesh(Arc::clone(&lod0), instances)
                .with_lods([MultiMeshLod3d {
                    material: None,
                    mesh: lod1.into(),
                    min_distance: 15.0,
                    max_screen_fraction: None,
                }])
                .with_lod_hysteresis(1.5),
            mat_a,
            skinned,
            Transform::IDENTITY,
        ))
        .id();
    propagate(&mut world);

    let mut table = InstanceTable::default();
    let mut sync = |world: &World| {
        table.begin_extraction();
        assert!(table.sync(world, &LodViews::default()));
        table.multi_lod_params(host).2
    };

    let gen0 = sync(&world);

    // 1. Moving host Transform must NOT bump lod_layout_generation.
    world.get_mut::<Transform>(host).unwrap().translation = Vec3::new(4.0, 1.0, -3.0);
    propagate(&mut world);
    assert_eq!(sync(&world), gen0, "host transform edit must keep LOD gen");

    // 2. Changing host material must NOT bump lod_layout_generation.
    world.entity_mut(host).insert(mat_b);
    assert_eq!(sync(&world), gen0, "host material edit must keep LOD gen");

    // 3. Rebasing world origin must NOT bump lod_layout_generation.
    world.insert_resource(WorldOriginOffset3d {
        accumulated_offset: [64.0, 0.0, -32.0],
        generation: 1,
        last_delta: Vec3::new(64.0, 0.0, -32.0),
    });
    assert_eq!(sync(&world), gen0, "world origin shift must keep LOD gen");

    // 4. Spawning an unrelated entity (shifting table.live) must NOT bump lod_layout_generation.
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
        Transform::from_translation(Vec3::new(10.0, 0.0, 0.0)),
    ));
    propagate(&mut world);
    assert_eq!(sync(&world), gen0, "prefix shift must keep LOD gen");

    // 5. Updating SkinnedMultiMesh3d palette count and base offset must NOT bump lod_layout_generation.
    world
        .get_mut::<SkinnedMultiMesh3d>(host)
        .unwrap()
        .palettes
        .set_shared_palettes(
            2,
            vec![
                Mat4::from_rotation_y(0.2),
                Mat4::IDENTITY,
                Mat4::from_rotation_y(-0.3),
                Mat4::IDENTITY,
            ],
            vec![0, 1],
            Vec::new(),
        )
        .unwrap();
    assert_eq!(
        sync(&world),
        gen0,
        "skinned palette count/layout update must keep LOD gen"
    );

    // 6. Sparse per-instance transform edit must NOT bump lod_layout_generation.
    world
        .get_mut::<MultiMesh3d>(host)
        .unwrap()
        .instances
        .set_transform_if_changed(
            0,
            Affine3A::from_rotation_translation(Quat::from_rotation_y(0.4), Vec3::X * -1.5),
        )
        .unwrap();
    assert_eq!(sync(&world), gen0, "sparse instance edit must keep LOD gen");

    // 7. Full replace_all MUST bump lod_layout_generation.
    world
        .get_mut::<MultiMesh3d>(host)
        .unwrap()
        .instances
        .replace_all(vec![
            MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(2.0, 0.0, 0.0)),
                ..Default::default()
            },
            MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(-2.0, 0.0, 0.0)),
                ..Default::default()
            },
        ])
        .unwrap();
    let gen1 = sync(&world);
    assert_eq!(gen1, gen0 + 1, "replace_all must bump LOD gen");

    // 8. Changing LOD hysteresis MUST bump lod_layout_generation.
    world.get_mut::<MultiMesh3d>(host).unwrap().lod_hysteresis = 2.5;
    let gen2 = sync(&world);
    assert_eq!(gen2, gen1 + 1, "lod_hysteresis change must bump LOD gen");

    // 9. Changing visible_count MUST bump lod_layout_generation.
    world.get_mut::<MultiMesh3d>(host).unwrap().visible_count = Some(1);
    let gen3 = sync(&world);
    assert_eq!(gen3, gen2 + 1, "visible_count change must bump LOD gen");
}
