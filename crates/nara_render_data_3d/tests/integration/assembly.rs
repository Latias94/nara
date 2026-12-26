use nara_asset::{
    Assets, allocate_anonymous_handle,
    model::{Material3dAsset, Material3dDescriptor, MeshAsset},
};
use nara_core::{Affine3A, Color, Vec3};
use nara_ecs::World;
use nara_geometry_gen::{AssemblySlotDesc, MeshAssembly3d, cuboid};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{
    Mesh3d, MeshAssemblyPartSpec, MeshAssemblySpawnError, MeshAssemblyTrySpawnError,
    NotShadowCaster, NotShadowReceiver, StandardMaterial, spawn_mesh_assembly,
    try_spawn_mesh_assembly,
};
use nara_scene::{
    Name,
    spatial::{ChildOf, Children, Transform},
};

fn build_two_part_specs(world: &mut World) -> Vec<MeshAssemblyPartSpec> {
    world.init_resource::<Assets<MeshAsset>>();
    world.init_resource::<Assets<Material3dAsset>>();

    let mut assembly = MeshAssembly3d::new();
    let body = assembly.add_slot(AssemblySlotDesc::new("body")).unwrap();
    let glass = assembly
        .add_slot(
            AssemblySlotDesc::new("glass")
                .with_cast_shadows(false)
                .with_receive_shadows(false),
        )
        .unwrap();
    assembly
        .add_mesh(body, &cuboid(Vec3::ONE).unwrap(), Affine3A::IDENTITY)
        .unwrap();
    assembly
        .add_mesh(
            glass,
            &cuboid(Vec3::splat(0.5)).unwrap(),
            Affine3A::from_translation(Vec3::new(0.0, 1.0, 0.0)),
        )
        .unwrap();
    let built = assembly.build_parts().unwrap();

    let mat_body = allocate_anonymous_handle::<Material3dAsset>().unwrap();
    world.resource_mut::<Assets<Material3dAsset>>().insert(
        mat_body,
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.4, 0.4, 0.4),
            ..Default::default()
        })
        .unwrap(),
    );
    let mat_glass = allocate_anonymous_handle::<Material3dAsset>().unwrap();
    world.resource_mut::<Assets<Material3dAsset>>().insert(
        mat_glass,
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgba(0.6, 0.8, 1.0, 0.5),
            ..Default::default()
        })
        .unwrap(),
    );

    built
        .parts
        .into_iter()
        .map(|part| {
            let material = if part.slot.name == "body" {
                mat_body
            } else {
                mat_glass
            };
            let mesh = allocate_anonymous_handle::<MeshAsset>().unwrap();
            world
                .resource_mut::<Assets<MeshAsset>>()
                .insert(mesh, part.mesh);
            MeshAssemblyPartSpec::new(part.slot.name, mesh, material)
                .with_cast_shadows(part.slot.cast_shadows)
                .with_receive_shadows(part.slot.receive_shadows)
                .with_local_transform(Transform::from_xyz(0.0, 0.5, 0.0))
                .with_layers(RenderLayers::layer(2))
        })
        .collect()
}

#[test]
fn spawn_mesh_assembly_creates_parented_children_with_exact_components() {
    let mut world = World::new();
    let specs = build_two_part_specs(&mut world);
    let root = world.spawn(Transform::from_xyz(5.0, 0.0, 0.0)).id();

    let spawned = spawn_mesh_assembly(&mut world, root, &specs).unwrap();
    assert_eq!(spawned.root, root);
    assert_eq!(spawned.parts.len(), 2);

    let children = world.get::<Children>(root).expect("parent has Children");
    assert_eq!(children.len(), 2);

    let body_entity = spawned.part("body").expect("body entity");
    assert_eq!(world.get::<ChildOf>(body_entity), Some(&ChildOf(root)));
    assert_eq!(world.get::<Name>(body_entity), Some(&Name::new("body")));
    assert_eq!(
        world.get::<Mesh3d>(body_entity),
        Some(&Mesh3d(specs[0].mesh.clone()))
    );
    assert_eq!(
        world.get::<StandardMaterial>(body_entity),
        Some(&StandardMaterial(specs[0].material.clone()))
    );
    assert_eq!(
        world.get::<Transform>(body_entity),
        Some(&Transform::from_xyz(0.0, 0.5, 0.0))
    );
    assert_eq!(
        world.get::<RenderLayers>(body_entity),
        Some(&RenderLayers::layer(2))
    );
    assert!(world.get::<NotShadowCaster>(body_entity).is_none());
    assert!(world.get::<NotShadowReceiver>(body_entity).is_none());

    let glass_entity = spawned.part("glass").expect("glass entity");
    assert_eq!(world.get::<ChildOf>(glass_entity), Some(&ChildOf(root)));
    assert_eq!(world.get::<Name>(glass_entity), Some(&Name::new("glass")));
    assert!(world.get::<NotShadowCaster>(glass_entity).is_some());
    assert!(world.get::<NotShadowReceiver>(glass_entity).is_some());

    spawned.despawn(&mut world);
    assert!(world.get_entity(body_entity).is_err());
    assert!(world.get_entity(glass_entity).is_err());
    assert!(
        world
            .get::<Children>(root)
            .is_none_or(|children| children.is_empty())
    );
}

#[test]
fn spawn_mesh_assembly_rolls_back_atomically_on_mid_spawn_validation_and_callback_failures() {
    let mut world = World::new();
    let specs = build_two_part_specs(&mut world);
    let root = world.spawn(Transform::IDENTITY).id();
    let live_meshes = |world: &mut World| world.query::<&Mesh3d>().iter(world).count();
    let live_children = |world: &mut World| world.query::<&ChildOf>().iter(world).count();
    assert_eq!(live_meshes(&mut world), 0);
    assert_eq!(live_children(&mut world), 0);

    // 1. Mid-spawn validation failure: part 0 is valid, part 1 has NaN translation.
    let mut bad_transform = specs.clone();
    bad_transform[1].local_transform = Transform::from_xyz(f32::NAN, 0.0, 0.0);
    let err = spawn_mesh_assembly(&mut world, root, &bad_transform).unwrap_err();
    assert!(matches!(
        err,
        MeshAssemblySpawnError::InvalidTransform { index: 1, ref name } if name == "glass"
    ));
    assert_eq!(live_meshes(&mut world), 0);
    assert_eq!(live_children(&mut world), 0);
    assert!(
        world
            .get::<Children>(root)
            .is_none_or(|children| children.is_empty())
    );
    let after_registration_entities = world.entities().count_spawned();

    // 2. Mid-spawn duplicate name failure: part 0 spawns, part 1 collides with part 0's name.
    let mut dup_name = specs.clone();
    dup_name[1].name = "body".into();
    let err = spawn_mesh_assembly(&mut world, root, &dup_name).unwrap_err();
    assert!(matches!(
        err,
        MeshAssemblySpawnError::DuplicatePartName { index: 1, ref name } if name == "body"
    ));
    assert_eq!(
        world.entities().count_spawned(),
        after_registration_entities
    );
    assert_eq!(live_meshes(&mut world), 0);
    assert_eq!(live_children(&mut world), 0);
    assert!(
        world
            .get::<Children>(root)
            .is_none_or(|children| children.is_empty())
    );

    // 3. Mid-spawn callback failure on part 1 after part 0 and part 1 entities were spawned.
    let mut created_ids = Vec::new();
    let err = try_spawn_mesh_assembly(&mut world, root, &specs, |entity, index, _| {
        created_ids.push(entity.id());
        if index == 1 {
            Err("simulated downstream failure")
        } else {
            Ok(())
        }
    })
    .unwrap_err();
    assert!(matches!(
        err,
        MeshAssemblyTrySpawnError::PartCallback {
            index: 1,
            ref name,
            source: "simulated downstream failure"
        } if name == "glass"
    ));
    assert_eq!(created_ids.len(), 2);
    for leaked in created_ids {
        assert!(world.get_entity(leaked).is_err());
    }
    assert_eq!(live_meshes(&mut world), 0);
    assert_eq!(live_children(&mut world), 0);
    assert!(
        world
            .get::<Children>(root)
            .is_none_or(|children| children.is_empty())
    );

    // 4. Missing parent and empty assembly errors.
    assert!(matches!(
        spawn_mesh_assembly(&mut world, root, &[]),
        Err(MeshAssemblySpawnError::EmptyAssembly)
    ));
    let ghost = world.spawn_empty().id();
    world.despawn(ghost);
    assert!(matches!(
        spawn_mesh_assembly(&mut world, ghost, &specs),
        Err(MeshAssemblySpawnError::MissingParent(e)) if e == ghost
    ));
}

#[test]
fn try_spawn_mesh_assembly_pre_validates_all_parts_before_mutating_world_or_calling_on_part() {
    let mut world = World::new();
    let specs = build_two_part_specs(&mut world);
    let root = world.spawn(Transform::IDENTITY).id();
    let initial_spawned = world.entities().count_spawned();

    let invalid_cases = [
        {
            let mut bad_transform = specs.clone();
            bad_transform[1].local_transform = Transform::from_xyz(f32::NAN, 0.0, 0.0);
            bad_transform
        },
        {
            let mut dup_name = specs.clone();
            dup_name[1].name = specs[0].name.clone();
            dup_name
        },
        {
            let mut empty_name = specs.clone();
            empty_name[1].name = "   ".into();
            empty_name
        },
    ];

    for bad_specs in invalid_cases {
        let mut on_part_calls = 0usize;
        let err = try_spawn_mesh_assembly(&mut world, root, &bad_specs, |_, _, _| {
            on_part_calls += 1;
            Ok::<(), &'static str>(())
        })
        .unwrap_err();
        assert!(matches!(err, MeshAssemblyTrySpawnError::Spawn(_)));
        assert_eq!(
            on_part_calls, 0,
            "on_part must not run when a later part fails pre-validation"
        );
        assert_eq!(world.entities().count_spawned(), initial_spawned);
        assert!(world.get::<Children>(root).is_none());
        assert_eq!(world.query::<&Mesh3d>().iter(&world).count(), 0);
        assert_eq!(world.query::<&ChildOf>().iter(&world).count(), 0);
    }
}
