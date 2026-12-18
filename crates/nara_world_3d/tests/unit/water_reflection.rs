use nara_render_3d::{Projection3d, RenderFeature3d};
use nara_scene::spatial::GlobalTransform3d;

use super::*;

#[test]
fn stale_reflections_retire_in_camera_order_across_insertion_orders() {
    let mut world = World::new();
    let mut pairs = std::array::from_fn::<_, 3, _>(|_| {
        (
            world.spawn_empty().id(),
            nara_asset::allocate_anonymous_handle::<RenderImage2d>().unwrap(),
        )
    });
    pairs.sort_unstable_by_key(|(camera, _)| camera.to_bits());
    // Deliberately oppose the handle order to exercise the camera key.
    let mut images = pairs.map(|(_, image)| image);
    images.sort_unstable_by(|left, right| right.cmp(left));
    for (pair, image) in pairs.iter_mut().zip(images) {
        pair.1 = image;
    }
    let expected = images;
    for order in [[2, 0, 1], [1, 0, 2]] {
        let mut managed = ManagedPlanarReflections::default();
        for index in order {
            let (camera, image) = pairs[index];
            managed.owned_cameras.insert(image, camera);
            managed
                .active_consumers
                .insert(image, RenderTarget::Image(image));
        }
        assert_eq!(managed.stale_images(), expected);
    }
}

fn extent() -> Extent2d {
    Extent2d::new(64, 64).unwrap()
}

fn primary_view(camera: Entity) -> ExtractedView {
    let viewport = ViewportRect::from_extent(extent()).unwrap();
    let pose = Mat4::from_rotation_translation(
        nara_core::Quat::from_rotation_x(-0.5_f32.atan()),
        Vec3::new(0.0, 3.0, 6.0),
    );
    let mapping = Projection3d::Perspective {
        fov_y: 0.7,
        near: 0.1,
        far: None,
    }
    .view_mapping(pose, viewport)
    .unwrap();
    ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        RenderTarget::PrimaryWindow,
        viewport,
        mapping,
        0,
        None,
    )
}

#[test]
fn reflection_excludes_bound_entities_and_preserves_the_default_layer() {
    let mut world = World::new();
    let primary = world
        .spawn((Camera3d::default(), RenderLayers::DEFAULT.with(5)))
        .id();
    let main = primary_view(primary);
    let mut rig =
        WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent()).unwrap();
    let mut water = Water3d::default();
    let binding = rig.bind_water(&mut water);
    assert!(water.planar_reflection_flip_x);
    assert_eq!(rig.reflection_layer_exclude, RenderLayers::NONE);
    let receiver = world
        .spawn((
            water,
            binding,
            GlobalTransform3d::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let sibling = world
        .spawn((
            Water3d::default(),
            GlobalTransform3d::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let camera = rig.camera_entity;
    rig.reflection_layer_exclude = RenderLayers::layer(5);
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let plan = rig
        .prepare_reflection_view(&mut world, &main, generation, 1)
        .unwrap();
    assert_eq!(plan.layers, RenderLayers::DEFAULT);
    let excluded = &world.get::<CameraEntityExclusions3d>(camera).unwrap().0;
    assert_eq!(*excluded, HashSet::from([receiver]));
    assert!(!excluded.contains(&sibling));

    let mapping = main.mapping_3d().unwrap();
    let frame = crate::gpu::test_frame([(primary, mapping), (camera, mapping)]);
    let mut water_feature = crate::WaterFeature3d::default();
    water_feature.extract(&world, &[&frame]);
    for view in frame.views() {
        let entities: HashSet<_> = water_feature.visible[&view.id]
            .surfaces
            .iter()
            .map(|&index| water_feature.surfaces[index].surface.entity)
            .collect();
        assert!(entities.contains(&sibling));
        assert_eq!(entities.contains(&receiver), view.camera_entity == primary);
    }

    world.entity_mut(receiver).remove::<WaterPlanarReflection>();
    rig.prepare_reflection_view(&mut world, &main, generation, 2)
        .unwrap();
    assert!(
        world
            .get::<CameraEntityExclusions3d>(camera)
            .unwrap()
            .0
            .is_empty()
    );
}

#[test]
fn extraction_retires_ecs_owned_rigs_and_preserves_manually_held_rigs() {
    let mut world = World::new();
    let automatic =
        WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent()).unwrap();
    let manual =
        WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent()).unwrap();
    let owner = world.spawn(automatic.clone()).id();
    extract_planar_reflections(&mut world);
    assert!(world.get_entity(automatic.camera_entity).is_ok());
    assert!(world.get_entity(manual.camera_entity).is_ok());

    assert!(world.despawn(owner));
    extract_planar_reflections(&mut world);
    assert!(world.get_entity(automatic.camera_entity).is_err());
    assert!(world.get_entity(manual.camera_entity).is_ok());

    let early =
        WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent()).unwrap();
    let owner = world.spawn(early.clone()).id();
    assert!(world.despawn(owner));
    extract_planar_reflections(&mut world);
    assert!(world.get_entity(early.camera_entity).is_err());
    assert!(world.get_entity(manual.camera_entity).is_ok());
    let primary = world.spawn(Camera3d::default()).id();
    manual
        .prepare_reflection_view(
            &mut world,
            &primary_view(primary),
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
        )
        .unwrap();
}

#[test]
fn producer_inherits_procedural_sky_and_authored_environment_map() {
    let mut world = World::new();
    let sky = ProceduralSky::default();
    let source = EnvironmentMapSource {
        image: nara_asset::AssetProductRef::primary(
            "0193f990-1111-7000-8000-000000000001".parse().unwrap(),
        ),
    };
    let main = primary_view(world.spawn((Camera3d::default(), sky, source)).id());
    let rig =
        WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent()).unwrap();
    let camera = rig.camera_entity;
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    rig.prepare_reflection_view(&mut world, &main, generation, 1)
        .unwrap();
    assert_eq!(world.get::<ProceduralSky>(camera), Some(&sky));
    assert_eq!(world.get::<EnvironmentMapSource>(camera), Some(&source));

    let override_sky = ProceduralSky::black();
    world
        .entity_mut(camera)
        .insert((
            override_sky,
            PlanarReflectionEnvironmentOverrides {
                skybox: true,
                environment_map: true,
                ..Default::default()
            },
        ))
        .remove::<EnvironmentMapSource>();
    rig.prepare_reflection_view(&mut world, &main, generation, 2)
        .unwrap();
    assert_eq!(world.get::<ProceduralSky>(camera), Some(&override_sky));
    assert!(world.get::<EnvironmentMapSource>(camera).is_none());
}

#[test]
fn producer_cuts_follow_the_primary_and_change_once_on_a_camera_swap() {
    let mut world = World::new();
    let primary = world.spawn(Camera3d::default()).id();
    let main = primary_view(primary);
    let rig =
        WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent()).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let cuts = |world: &World| {
        (
            world.get::<CameraCut3d>(rig.camera_entity).copied(),
            world.get::<CameraLightingCut3d>(rig.camera_entity).copied(),
        )
    };
    rig.prepare_reflection_view(&mut world, &main, generation, 1)
        .unwrap();
    assert_eq!(cuts(&world), (None, None));

    let light = CameraLightingCut3d::default();
    world.entity_mut(primary).insert(light);
    rig.prepare_reflection_view(&mut world, &main, generation, 2)
        .unwrap();
    assert_eq!(cuts(&world), (None, Some(light)));

    let geometry = CameraCut3d::default();
    world.entity_mut(primary).insert(geometry);
    rig.prepare_reflection_view(&mut world, &main, generation, 3)
        .unwrap();
    assert_eq!(cuts(&world), (Some(geometry), Some(light)));

    let secondary = world.spawn(Camera3d::default()).id();
    let replacement = ExtractedView {
        camera_entity: secondary,
        ..main
    };
    rig.prepare_reflection_view(&mut world, &replacement, generation, 4)
        .unwrap();
    let switched = cuts(&world);
    assert!(switched.0.unwrap().revision() > geometry.revision());
    assert!(switched.1.unwrap().revision() > light.revision());
    rig.prepare_reflection_view(&mut world, &replacement, generation, 4)
        .unwrap();
    assert_eq!(cuts(&world), switched);

    world
        .get_mut::<Camera3d>(secondary)
        .unwrap()
        .reset_history();
    let cut = world.get::<Camera3d>(secondary).unwrap().history_cut;
    rig.prepare_reflection_view(&mut world, &replacement, generation, 5)
        .unwrap();
    assert_eq!(cuts(&world), (cut, switched.1));
}

#[test]
fn disabled_planar_reflection_rig_preserves_producer_camera_and_reappears_on_enable() {
    use nara_ecs::Disabled;
    use nara_render_3d::Projection3d;
    use nara_scene::spatial::Transform3d;

    let mut world = World::new();
    let extent = Extent2d::new(64, 64).unwrap();
    let mut rig =
        WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent).unwrap();
    let mut water = Water3d::default();
    let binding = rig.bind_water(&mut water);
    world.spawn((water, binding));
    let owner = world.spawn(rig.clone()).id();
    let camera = world.spawn((Camera3d::default(), RenderLayers::ALL)).id();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let pose = Transform3d::from_translation(Vec3::new(0., 3., 6.))
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap()
        .affine()
        .into();
    let main = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
        viewport,
        Projection3d::Perspective {
            fov_y: 0.7,
            near: 0.1,
            far: None,
        }
        .view_mapping(pose, viewport)
        .unwrap(),
        0,
        None,
    );

    let extract_views = |world: &mut World| -> usize {
        let mut views = AdditionalViews::default();
        views.extend(ViewDimension::ThreeD, [main]);
        world.insert_resource(views);
        extract_planar_reflections(world);
        world
            .resource::<AdditionalViews>()
            .views(ViewDimension::ThreeD)
            .unwrap()
            .len()
    };

    let first = extract_views(&mut world);
    world.entity_mut(owner).insert(Disabled);
    let disabled = extract_views(&mut world);
    assert!(world.get::<Camera3d>(rig.camera_entity).is_some());
    world.entity_mut(owner).remove::<Disabled>();
    let reenabled = extract_views(&mut world);
    assert_eq!([first, disabled, reenabled], [2, 1, 2]);
    assert!(world.get::<Camera3d>(rig.camera_entity).is_some());

    // Actual despawn permanently retires the managed camera.
    world.despawn(owner);
    let despawned = extract_views(&mut world);
    assert_eq!(despawned, 1);
    assert!(world.get::<Camera3d>(rig.camera_entity).is_none());
}

#[test]
fn replacement_retires_both_producers_and_preserves_the_manual_camera() {
    for (in_place, extract_before_despawn) in [(false, true), (true, true), (true, false)] {
        let mut world = World::new();
        let main = primary_view(world.spawn(Camera3d::default()).id());
        let extract = |world: &mut World| {
            let mut views = AdditionalViews::default();
            views.extend(ViewDimension::ThreeD, [main]);
            world.insert_resource(views);
            extract_planar_reflections(world);
        };
        let create = |world: &mut World| {
            WaterPlanarReflectionRig3d::create(world, Vec3::ZERO, Vec3::Y, extent()).unwrap()
        };
        let manual = create(&mut world);
        let initial = create(&mut world);
        let owner = world
            .spawn((initial.clone(), AlwaysRenderPlanarReflection))
            .id();
        extract(&mut world);
        let replacement = create(&mut world);
        if in_place {
            *world.get_mut::<WaterPlanarReflectionRig3d>(owner).unwrap() = replacement.clone();
        } else {
            world.entity_mut(owner).insert(replacement.clone());
        }
        if extract_before_despawn {
            extract(&mut world);
            assert!(world.get::<Camera3d>(initial.camera_entity).is_none());
            assert!(world.get::<Camera3d>(replacement.camera_entity).is_some());
            let managed = world.resource::<ManagedPlanarReflections>();
            assert_eq!(
                managed.owned_cameras.get(&replacement.target.image()),
                Some(&replacement.camera_entity)
            );
            assert!(
                managed
                    .active_consumers
                    .contains_key(&replacement.target.image())
            );
        }
        world.despawn(owner);
        extract(&mut world);
        for rig in [initial, replacement] {
            assert!(world.get::<Camera3d>(rig.camera_entity).is_none());
            assert!(
                !world
                    .resource::<WaterPlanarReflections>()
                    .0
                    .contains_key(&rig.target.image())
            );
        }
        let managed = world.resource::<ManagedPlanarReflections>();
        assert!(managed.owned_cameras.is_empty());
        assert!(managed.active_consumers.is_empty());
        assert!(world.get::<Camera3d>(manual.camera_entity).is_some());
    }
}

#[test]
fn consecutive_in_place_writes_retire_even_the_unobserved_middle_camera() {
    let mut world = World::new();
    let create = |world: &mut World| {
        WaterPlanarReflectionRig3d::create(world, Vec3::ZERO, Vec3::Y, extent()).unwrap()
    };
    let manual = create(&mut world);
    let manual_copy = manual.clone();
    drop(manual_copy);
    let [a, b, c] = std::array::from_fn(|_| create(&mut world));
    let cameras = [a.camera_entity, b.camera_entity, c.camera_entity];
    let owner = world.spawn(a).id();
    extract_planar_reflections(&mut world);
    let mut rig = world.get_mut::<WaterPlanarReflectionRig3d>(owner).unwrap();
    *rig = b;
    *rig = c;
    world.despawn(owner);
    extract_planar_reflections(&mut world);
    for camera in cameras {
        assert!(world.get_entity(camera).is_err());
    }
    assert!(world.get::<Camera3d>(manual.camera_entity).is_some());
}

#[test]
fn mismatched_rigs_never_claim_another_camera_or_keep_their_old_producer_alive() {
    let mut world = World::new();
    let create = |world: &mut World| {
        WaterPlanarReflectionRig3d::create(world, Vec3::ZERO, Vec3::Y, extent()).unwrap()
    };
    let [a, b, manual] = std::array::from_fn(|_| create(&mut world));
    let first = world.spawn(a.clone()).id();
    let second = world.spawn(b.clone()).id();
    let shared = world.spawn(b.clone()).id();
    extract_planar_reflections(&mut world);
    world
        .get_mut::<WaterPlanarReflectionRig3d>(first)
        .unwrap()
        .camera_entity = b.camera_entity;
    world
        .get_mut::<WaterPlanarReflectionRig3d>(second)
        .unwrap()
        .camera_entity = a.camera_entity;
    extract_planar_reflections(&mut world);
    assert!(world.get_entity(a.camera_entity).is_err());
    assert!(world.get::<Camera3d>(b.camera_entity).is_some());
    world.despawn(first);
    world.despawn(second);
    extract_planar_reflections(&mut world);
    assert!(world.get::<Camera3d>(b.camera_entity).is_some());
    world
        .get_mut::<WaterPlanarReflectionRig3d>(shared)
        .unwrap()
        .view_id = manual.view_id;
    extract_planar_reflections(&mut world);
    assert!(world.get_entity(b.camera_entity).is_err());
    assert!(world.get::<Camera3d>(manual.camera_entity).is_some());
}

#[test]
fn disabled_producer_is_discovered_after_owner_despawns_before_first_extract() {
    let mut world = World::new();
    let rig =
        WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent()).unwrap();
    let camera = rig.camera_entity;
    let owner = world.spawn(rig).id();
    world.entity_mut(camera).insert(nara_ecs::Disabled);
    world.despawn(owner);
    extract_planar_reflections(&mut world);
    assert!(world.get_entity(camera).is_err());
}

#[test]
fn manually_held_rig_survives_automatic_extraction() {
    let mut world = World::new();
    let rig = WaterPlanarReflectionRig3d::create(
        &mut world,
        Vec3::ZERO,
        Vec3::Y,
        Extent2d::new(64, 64).unwrap(),
    )
    .unwrap();
    extract_planar_reflections(&mut world);
    assert!(world.get::<Camera3d>(rig.camera_entity).is_some());
}

#[test]
fn automatic_reflection_follows_pond_visibility_and_external_consumers() {
    let mut world = World::new();
    let camera = world.spawn(Camera3d::default()).id();
    let main = primary_view(camera);
    let mut rig =
        WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent()).unwrap();
    let mut water = Water3d {
        size: nara_core::Vec2::splat(2.0),
        ..Default::default()
    };
    let binding = rig.bind_water(&mut water);
    world.spawn((
        water,
        binding,
        GlobalTransform3d::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let owner = world.spawn(rig).id();
    let mut away = main;
    let pose = nara_scene::spatial::Transform3d::from_xyz(0.0, 3.0, 6.0)
        .try_looking_at(Vec3::Z * 12.0, Vec3::Y)
        .unwrap();
    away.mapping = Projection3d::Perspective {
        fov_y: 0.7,
        near: 0.1,
        far: None,
    }
    .view_mapping(pose.affine().into(), main.viewport)
    .unwrap()
    .into();
    let count = |world: &mut World, view| {
        let mut views = AdditionalViews::default();
        views.extend(ViewDimension::ThreeD, [view]);
        world.insert_resource(views);
        extract_planar_reflections(world);
        world
            .resource::<AdditionalViews>()
            .views(ViewDimension::ThreeD)
            .unwrap()
            .len()
    };
    assert_eq!(count(&mut world, main), 2);
    assert_eq!(count(&mut world, away), 1);
    assert!(
        !world
            .resource::<WaterPlanarReflections>()
            .0
            .contains_key(&binding.0)
    );
    world.entity_mut(owner).insert(AlwaysRenderPlanarReflection);
    assert_eq!(count(&mut world, away), 2);
}
