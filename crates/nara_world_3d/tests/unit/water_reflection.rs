use nara_render_3d::{CameraProjection, RenderFeature3d};
use nara_scene::spatial::GlobalTransform;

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

#[test]
fn unified_renderer_world_and_vfx_schedules_have_no_ambiguities() {
    use nara_app::FixedTime;
    use nara_ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings};
    use nara_scene::{
        FloatingOrigin3d,
        spatial::{SpatialPlugin, Transform},
    };

    let mut app = App::new();
    app.add_plugins((
        nara_asset::AssetPlugin,
        SpatialPlugin,
        nara_render_core::RenderPlugin::default(),
        nara_render_3d::Render3dCorePlugin,
        crate::World3dSimulationPlugin,
        crate::World3dRenderPlugin,
        nara_vfx_3d::Vfx3dSimulationPlugin,
        nara_vfx_3d::Vfx3dRenderPlugin,
    ))
    .unwrap();
    for stage in [
        CoreStage::FixedUpdate,
        CoreStage::PostUpdate,
        CoreStage::Extract,
    ] {
        app.set_schedule_build_settings(
            stage,
            ScheduleBuildSettings {
                ambiguity_detection: LogLevel::Error,
                ..Default::default()
            },
        )
        .unwrap();
    }
    app.set_schedule_build_settings(
        WorldOriginRebase,
        ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        },
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    world.spawn((FloatingOrigin3d, Transform::from_xyz(48_000.0, 0.0, 0.0)));
    world.spawn(nara_render_3d::DayNightCycle3d::default());
    world.spawn(Camera::pbr_3d());
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    app.update().unwrap();
}

#[test]
fn rebase_moves_reflection_planes_in_their_owner_domains() {
    use nara_app::FixedTime;
    use nara_ecs::{
        ChildOf, Disabled,
        bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings},
    };
    use nara_scene::{
        FloatingOrigin3d, WorldOriginOffset3d,
        spatial::{OriginExempt, SpatialPlugin, Transform},
    };

    let mut app = App::new();
    app.add_plugins((
        nara_asset::AssetPlugin,
        SpatialPlugin,
        crate::World3dSimulationPlugin,
    ))
    .unwrap();
    install_planar_reflection_extraction(&mut app).unwrap();
    app.set_schedule_build_settings(
        WorldOriginRebase,
        ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        },
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let delta = Vec3::X * 16_777_216.0;
    let plane = delta + Vec3::X * 4.0;
    let root = world
        .spawn((FloatingOrigin3d, Transform::from_translation(delta)))
        .id();
    let exempt = world.spawn((OriginExempt, Disabled)).id();
    let movable_rig = WaterPlanarReflectionRig3d::create(world, plane, Vec3::Y, extent()).unwrap();
    let exempt_rig = WaterPlanarReflectionRig3d::create(world, plane, Vec3::Y, extent()).unwrap();
    let movable = world
        .spawn((
            movable_rig,
            ChildOf(root),
            Transform::from_xyz(3.0, 0.0, 0.0),
        ))
        .id();
    let exempt = world.spawn((exempt_rig, ChildOf(exempt), Disabled)).id();

    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let world = app.world();
    assert_eq!(world.resource::<WorldOriginOffset3d>().last_delta, delta);
    assert_eq!(
        world
            .get::<WaterPlanarReflectionRig3d>(movable)
            .unwrap()
            .plane_origin,
        Vec3::X * 3.0
    );
    assert_eq!(
        world
            .get::<WaterPlanarReflectionRig3d>(exempt)
            .unwrap()
            .plane_origin,
        plane
    );
}

fn primary_view(camera: Entity) -> ExtractedView {
    let viewport = ViewportRect::from_extent(extent()).unwrap();
    let pose = Mat4::from_rotation_translation(
        nara_core::Quat::from_rotation_x(-0.5_f32.atan()),
        Vec3::new(0.0, 3.0, 6.0),
    );
    let mapping = CameraProjection::Perspective {
        fov_y: 0.7,
        near: 0.1,
        far: None,
    }
    .view_mapping(pose, viewport)
    .unwrap();
    ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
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
        .spawn(Camera::pbr_3d().with_render_layers(RenderLayers::DEFAULT.with(5)))
        .id();
    let main = ExtractedView {
        view_layers: world.get::<Camera>(primary).unwrap().render_layers.mask(),
        ..primary_view(primary)
    };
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
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let sibling = world
        .spawn((
            Water3d::default(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let camera = rig.camera_entity;
    assert!(
        world
            .get::<nara_render_data::InternalViewProducer>(camera)
            .is_some()
    );
    rig.reflection_layer_exclude = RenderLayers::layer(5);
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let plan = rig
        .prepare_reflection_view(&mut world, &main, generation, 1)
        .unwrap();
    assert_eq!(plan.layers, RenderLayers::DEFAULT);
    assert_eq!(plan.view.view_layers, plan.layers.mask());
    assert!(!world.get::<Camera>(camera).unwrap().enabled);
    let parent = world
        .get::<nara_render_3d::PbrViewInheritance>(camera)
        .unwrap();
    assert_eq!((parent.consumer, parent.camera), (main.id, primary));
    let excluded = &world.get::<CameraEntityExclusions3d>(camera).unwrap().0;
    assert_eq!(*excluded, HashSet::from([receiver]));
    assert!(!excluded.contains(&sibling));

    let mapping = main.mapping_3d().unwrap();
    let frame = crate::gpu::test_frame(&world, [(primary, mapping), (camera, mapping)]);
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
    let primary = world.spawn(Camera::pbr_3d()).id();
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
    let main = primary_view(world.spawn((Camera::pbr_3d(), sky, source)).id());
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
    let primary = world.spawn(Camera::pbr_3d()).id();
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

    let secondary = world.spawn(Camera::pbr_3d()).id();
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

    world.get_mut::<Camera>(secondary).unwrap().reset_history();
    let cut = world
        .get::<Camera>(secondary)
        .unwrap()
        .pbr()
        .unwrap()
        .history_cut;
    rig.prepare_reflection_view(&mut world, &replacement, generation, 5)
        .unwrap();
    assert_eq!(cuts(&world), (cut, switched.1));
}

#[test]
fn disabled_planar_reflection_rig_preserves_producer_camera_and_reappears_on_enable() {
    use nara_ecs::Disabled;
    use nara_render_3d::CameraProjection;
    use nara_scene::spatial::Transform;

    let mut world = World::new();
    let extent = Extent2d::new(64, 64).unwrap();
    let mut rig =
        WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent).unwrap();
    let mut water = Water3d::default();
    let binding = rig.bind_water(&mut water);
    world.spawn((water, binding));
    let owner = world.spawn(rig.clone()).id();
    let camera = world
        .spawn(Camera::pbr_3d().with_render_layers(RenderLayers::ALL))
        .id();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let pose = Transform::from_translation(Vec3::new(0., 3., 6.))
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap()
        .affine()
        .into();
    let main = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        world.get::<Camera>(camera).unwrap().render_layers.mask(),
        RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
        viewport,
        CameraProjection::Perspective {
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
    assert!(world.get::<Camera>(rig.camera_entity).is_some());
    world.entity_mut(owner).remove::<Disabled>();
    let reenabled = extract_views(&mut world);
    assert_eq!([first, disabled, reenabled], [2, 1, 2]);
    assert!(world.get::<Camera>(rig.camera_entity).is_some());

    // Actual despawn permanently retires the managed camera.
    world.despawn(owner);
    let despawned = extract_views(&mut world);
    assert_eq!(despawned, 1);
    assert!(world.get::<Camera>(rig.camera_entity).is_none());
}

#[test]
fn replacement_retires_both_producers_and_preserves_the_manual_camera() {
    for (in_place, extract_before_despawn) in [(false, true), (true, true), (true, false)] {
        let mut world = World::new();
        let main = primary_view(world.spawn(Camera::pbr_3d()).id());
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
            assert!(world.get::<Camera>(initial.camera_entity).is_none());
            assert!(world.get::<Camera>(replacement.camera_entity).is_some());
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
            assert!(world.get::<Camera>(rig.camera_entity).is_none());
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
        assert!(world.get::<Camera>(manual.camera_entity).is_some());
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
    assert!(world.get::<Camera>(manual.camera_entity).is_some());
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
    assert!(world.get::<Camera>(b.camera_entity).is_some());
    world.despawn(first);
    world.despawn(second);
    extract_planar_reflections(&mut world);
    assert!(world.get::<Camera>(b.camera_entity).is_some());
    world
        .get_mut::<WaterPlanarReflectionRig3d>(shared)
        .unwrap()
        .view_id = manual.view_id;
    extract_planar_reflections(&mut world);
    assert!(world.get_entity(b.camera_entity).is_err());
    assert!(world.get::<Camera>(manual.camera_entity).is_some());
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
fn rebuilt_policy_keeps_unspawned_camera_alive() {
    let mut world = World::new();
    let rig = WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent())
        .unwrap()
        .with_refresh_policy(PlanarReflectionRefreshPolicy::EveryNFrames(3));
    extract_planar_reflections(&mut world);
    assert!(world.get::<Camera>(rig.camera_entity).is_some());
}

#[test]
fn external_read_forces_refresh_during_cadence_skip() {
    let mut world = World::new();
    let main = primary_view(world.spawn(Camera::pbr_3d()).id());
    let rig = WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent())
        .unwrap()
        .with_refresh_policy(PlanarReflectionRefreshPolicy::EveryNFrames(4));
    let image = rig.target.image();
    world.spawn((rig, AlwaysRenderPlanarReflection));
    assert_eq!(
        extract_with_mock_publish(&mut world, main, image, Some(extent())),
        2
    );
    let other = RenderImage2d::allocate_handle().unwrap();
    let mut targets = world.resource_mut::<RenderImageTargets>();
    targets.insert(RenderImagePacket::new(other, extent()).unwrap());
    targets.add_dependency(RenderTargetDependency {
        producer: image,
        consumer: RenderTarget::Image(other),
    });
    assert_eq!(
        extract_with_mock_publish(&mut world, main, image, Some(extent())),
        2
    );
    assert_eq!(
        world.resource::<RenderImageTargets>().state(image),
        ImageTargetState::Active
    );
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
    assert!(world.get::<Camera>(rig.camera_entity).is_some());
}

#[test]
fn automatic_reflection_follows_pond_visibility_and_external_consumers() {
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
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
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let producer = rig.camera_entity;
    let hidden = world
        .spawn((
            water,
            binding,
            GlobalTransform::IDENTITY,
            InheritedVisibility::HIDDEN,
        ))
        .id();
    let owner = world.spawn(rig).id();
    let mut away = main;
    let pose = nara_scene::spatial::Transform::from_xyz(0.0, 3.0, 6.0)
        .try_looking_at(Vec3::Z * 12.0, Vec3::Y)
        .unwrap();
    away.mapping = CameraProjection::Perspective {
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
    let exclusions = &world.get::<CameraEntityExclusions3d>(producer).unwrap().0;
    assert!(exclusions.contains(&hidden));
    assert_eq!(exclusions.len(), 2);
    assert_eq!(count(&mut world, away), 1);
    let targets = world.resource::<RenderImageTargets>();
    assert_eq!(targets.state(binding.0), ImageTargetState::Dormant);
    let views = nara_render_core::ExtractedViews::default();
    let mut builder = nara_render_core::RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image_targets(targets);
    assert!(builder.build().unwrap().packets().is_empty());
    assert!(
        !world
            .resource::<WaterPlanarReflections>()
            .0
            .contains_key(&binding.0)
    );
    assert_eq!(count(&mut world, main), 2);
    assert_eq!(
        world.resource::<RenderImageTargets>().state(binding.0),
        ImageTargetState::Active
    );
    world.entity_mut(owner).insert(AlwaysRenderPlanarReflection);
    assert_eq!(count(&mut world, away), 2);
}

fn view_at(camera: Entity, eye: Vec3, look_at: Vec3, fov_y: f32) -> ExtractedView {
    let viewport = ViewportRect::from_extent(extent()).unwrap();
    let pose = nara_scene::spatial::Transform::from_translation(eye)
        .try_looking_at(look_at, Vec3::Y)
        .unwrap()
        .affine()
        .into();
    let mapping = CameraProjection::Perspective {
        fov_y,
        near: 0.1,
        far: None,
    }
    .view_mapping(pose, viewport)
    .unwrap();
    ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::PrimaryWindow,
        viewport,
        mapping,
        0,
        None,
    )
}

fn extract_with_mock_publish(
    world: &mut World,
    view: ExtractedView,
    image: Handle<RenderImage2d>,
    publish_extent: Option<Extent2d>,
) -> usize {
    let mut views = AdditionalViews::default();
    views.extend(ViewDimension::ThreeD, [view]);
    world.insert_resource(views);
    extract_planar_reflections(world);
    let count = world
        .resource::<AdditionalViews>()
        .views(ViewDimension::ThreeD)
        .unwrap()
        .len();
    if count == 2
        && let Some(extent) = publish_extent
        && let Some(reflections) = world.get_resource::<WaterPlanarReflections>()
    {
        reflections
            .history_handle()
            .lock()
            .unwrap()
            .insert_mock_live(image, extent, view.id);
    }
    count
}

#[test]
fn refresh_policy_defaults_to_every_frame_and_clamps_zero_safely() {
    assert_eq!(
        PlanarReflectionRefreshPolicy::default(),
        PlanarReflectionRefreshPolicy::EveryFrame
    );
    assert_eq!(
        PlanarReflectionRefreshPolicy::EveryFrame.effective_interval(),
        1
    );
    assert_eq!(
        PlanarReflectionRefreshPolicy::EveryNFrames(0).effective_interval(),
        1
    );
    assert_eq!(
        PlanarReflectionRefreshPolicy::EveryNFrames(1).effective_interval(),
        1
    );
    assert_eq!(
        PlanarReflectionRefreshPolicy::EveryNFrames(3).effective_interval(),
        3
    );

    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let main = primary_view(camera);

    for policy in [
        PlanarReflectionRefreshPolicy::EveryFrame,
        PlanarReflectionRefreshPolicy::EveryNFrames(0),
        PlanarReflectionRefreshPolicy::EveryNFrames(1),
    ] {
        let mut rig = WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent())
            .unwrap()
            .with_refresh_policy(policy);
        assert_eq!(rig.refresh_policy(), policy);
        let mut water = Water3d::default();
        let binding = rig.bind_water(&mut water);
        let water_entity = world
            .spawn((
                water,
                binding,
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
            ))
            .id();
        let image = rig.target.image();
        let owner = world.spawn(rig).id();
        let counts: Vec<_> = (0..4)
            .map(|_| extract_with_mock_publish(&mut world, main, image, Some(extent())))
            .collect();
        assert_eq!(counts, vec![2, 2, 2, 2], "policy {policy:?}");
        world.despawn(owner);
        world.despawn(water_entity);
        extract_planar_reflections(&mut world);
    }
}

#[test]
fn every_n_frames_reuses_live_history_and_never_skips_when_history_is_missing() {
    for interval in [2_u32, 3_u32] {
        let mut world = World::new();
        let camera = world.spawn(Camera::pbr_3d()).id();
        let main = primary_view(camera);
        let mut rig = WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent())
            .unwrap()
            .with_refresh_policy(PlanarReflectionRefreshPolicy::EveryNFrames(interval));
        let mut water = Water3d::default();
        let binding = rig.bind_water(&mut water);
        world.spawn((
            water,
            binding,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let image = rig.target.image();
        world.spawn(rig);

        // Missing history must force an immediate refresh on every frame until published.
        assert_eq!(extract_with_mock_publish(&mut world, main, image, None), 2);
        assert_eq!(extract_with_mock_publish(&mut world, main, image, None), 2);

        // Publish on refresh frame 0, then verify exact cadence over two full periods.
        let mut observed = Vec::new();
        for _ in 0..(interval as usize * 2 + 1) {
            observed.push(extract_with_mock_publish(
                &mut world,
                main,
                image,
                Some(extent()),
            ));
            let state = world.resource::<RenderImageTargets>().state(image);
            assert_eq!(
                state,
                if observed.last() == Some(&2) {
                    ImageTargetState::Active
                } else {
                    ImageTargetState::Retained
                }
            );
            // On skipped frames the reflection resource still holds a live reusable entry.
            assert!(
                world
                    .resource::<WaterPlanarReflections>()
                    .0
                    .contains_key(&image)
            );
        }
        let expected: Vec<usize> = (0..(interval as usize * 2 + 1))
            .map(|frame| if frame % interval as usize == 0 { 2 } else { 1 })
            .collect();
        assert_eq!(observed, expected, "interval {interval}");
        world
            .entity_mut(camera)
            .insert(CameraLightingCut3d::default());
        assert_eq!(
            extract_with_mock_publish(&mut world, main, image, Some(extent())),
            2
        );
        assert_eq!(
            world.resource::<RenderImageTargets>().state(image),
            ImageTargetState::Active
        );
        assert_eq!(
            extract_with_mock_publish(&mut world, main, image, Some(extent())),
            1
        );
        assert_eq!(
            world.resource::<RenderImageTargets>().state(image),
            ImageTargetState::Retained
        );
    }
}

#[test]
fn every_n_frames_forces_immediate_refresh_on_plane_resize_camera_jump_cut_and_history_loss() {
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let main = view_at(camera, Vec3::new(0.0, 3.0, 6.0), Vec3::ZERO, 0.7);
    let mut rig = WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent())
        .unwrap()
        .with_refresh_policy(PlanarReflectionRefreshPolicy::EveryNFrames(4));
    let mut water = Water3d::default();
    let binding = rig.bind_water(&mut water);
    world.spawn((
        water,
        binding,
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let image = rig.target.image();
    let owner = world.spawn(rig).id();

    // Frame 0 refreshes, frame 1 reuses history.
    assert_eq!(
        extract_with_mock_publish(&mut world, main, image, Some(extent())),
        2
    );
    assert_eq!(
        extract_with_mock_publish(&mut world, main, image, Some(extent())),
        1
    );

    let excluded = world.spawn_empty().id();
    world
        .entity_mut(camera)
        .insert(CameraEntityExclusions3d([excluded].into_iter().collect()));
    assert_eq!(
        extract_with_mock_publish(&mut world, main, image, Some(extent())),
        2
    );
    assert_eq!(
        extract_with_mock_publish(&mut world, main, image, Some(extent())),
        1
    );
    world
        .entity_mut(camera)
        .remove::<CameraEntityExclusions3d>();
    assert_eq!(
        extract_with_mock_publish(&mut world, main, image, Some(extent())),
        2
    );
    // 1) Reflection plane height shift forces immediate refresh.
    world
        .get_mut::<WaterPlanarReflectionRig3d>(owner)
        .unwrap()
        .plane_origin
        .y = 0.25;
    assert_eq!(
        extract_with_mock_publish(&mut world, main, image, Some(extent())),
        2
    );
    assert_eq!(
        extract_with_mock_publish(&mut world, main, image, Some(extent())),
        1
    );

    // 2) Target extent resize forces immediate refresh (old history extent mismatches).
    let resized = Extent2d::new(128, 64).unwrap();
    {
        let mut rig = world.get_mut::<WaterPlanarReflectionRig3d>(owner).unwrap();
        rig.target = RenderImagePacket::new(image, resized)
            .unwrap()
            .with_hdr()
            .with_post_process_mode(PostProcessMode::Disabled);
    }
    assert_eq!(
        extract_with_mock_publish(&mut world, main, image, Some(resized)),
        2
    );
    assert_eq!(
        extract_with_mock_publish(&mut world, main, image, Some(resized)),
        1
    );

    // 3) Large camera jump (> 1.5 m) forces immediate refresh.
    let mut jumped = view_at(
        camera,
        Vec3::new(4.0, 3.0, 6.0),
        Vec3::new(4.0, 0.0, 0.0),
        0.7,
    );
    jumped.id = main.id;
    assert_eq!(
        extract_with_mock_publish(&mut world, jumped, image, Some(resized)),
        2
    );
    assert_eq!(
        extract_with_mock_publish(&mut world, jumped, image, Some(resized)),
        1
    );

    // 4) Explicit CameraCut3d forces immediate refresh even with identical pose.
    world.entity_mut(camera).insert(CameraCut3d::default());
    assert_eq!(
        extract_with_mock_publish(&mut world, jumped, image, Some(resized)),
        2
    );
    assert_eq!(
        extract_with_mock_publish(&mut world, jumped, image, Some(resized)),
        1
    );

    // 5) Missing/cleared history (e.g. device reset) forces immediate refresh.
    let cache = world.resource::<WaterPlanarReflections>().history_handle();
    let retired = std::mem::take(&mut *crate::gpu::cache_lock(&cache));
    drop(retired);
    assert_eq!(
        extract_with_mock_publish(&mut world, jumped, image, Some(resized)),
        2
    );
}

#[test]
fn managed_reflection_inherits_resolved_consumer_fog_once_unless_overridden() {
    use nara_render_core::{ExtractedViews, RenderFrameBuilder};
    use nara_render_data::{
        AtmosphereSet, AtmosphereSettings, FogVolumeSettings, ViewVolumeWeights, VolumeObserver,
        VolumeWeight,
    };
    use nara_render_data_3d::ResolvedAtmosphere;
    use nara_scene::spatial::Transform;
    let mut app = App::new();
    app.add_plugins(nara_render_3d::Render3dPlugins).unwrap();
    install_planar_reflection_extraction(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent())
        .unwrap()
        .with_hdr();
    world.resource_mut::<RenderImageTargets>().insert(image);
    let pose = Transform::from_xyz(0., 3., 6.)
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    let camera = world
        .spawn((
            Camera::pbr_3d().with_target(RenderTarget::Image(image.image())),
            pose,
            Fog3d {
                base_height: 10.,
                ..Default::default()
            },
        ))
        .id();
    let rig = WaterPlanarReflectionRig3d::create(world, Vec3::ZERO, Vec3::Y, extent()).unwrap();
    let (producer, target, id) = (rig.camera_entity, rig.target, rig.view_id);
    use nara_render_data_3d::VolumetricGodrays3d;
    world.entity_mut(camera).insert(VolumetricGodrays3d {
        enabled: true,
        ..Default::default()
    });
    world.spawn((rig, AlwaysRenderPlanarReflection));
    let payload = world
        .spawn(AtmosphereSettings {
            godrays: Some(nara_render_data::GodrayVolumeSettings {
                intensity: 2.,
                ..Default::default()
            }),
            fog: Some(FogVolumeSettings {
                base_height: 30.,
                ..Default::default()
            }),
            ..Default::default()
        })
        .id();
    app.add_systems(
        CoreStage::Extract,
        (move |views: Res<ExtractedViews>, mut weights: ResMut<ViewVolumeWeights>| {
            let generation = weights.generation() + 1;
            weights.begin(generation);
            let main = views
                .as_slice()
                .iter()
                .find(|v| v.camera_entity == camera)
                .unwrap();
            weights.insert(
                main.id,
                VolumeObserver::Eye {
                    position: Vec3::ZERO,
                    exempt: false,
                },
                vec![VolumeWeight {
                    entity: payload,
                    priority: 1,
                    weight: 0.5,
                }],
            );
        })
        .in_set(AtmosphereSet::Weights),
    )
    .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    for (index, height) in [(1, 20.), (2, 20.), (3, 70.)] {
        if index == 2 {
            app.world_mut()
                .unwrap()
                .entity_mut(producer)
                .insert(VolumetricGodrays3d {
                    enabled: false,
                    ..Default::default()
                });
        }
        if index == 3 {
            app.world_mut().unwrap().entity_mut(producer).insert((
                PlanarReflectionEnvironmentOverrides {
                    fog: true,
                    ..Default::default()
                },
                Fog3d {
                    base_height: 70.,
                    ..Default::default()
                },
            ));
        }
        app.update().unwrap();
        let views = app.world().resource::<ExtractedViews>();
        assert_eq!(views.as_slice().len(), 2);
        assert_eq!(app.world().resource::<ViewVolumeWeights>().get(id).len(), 1);
        assert_eq!(app.world().get::<Fog3d>(producer).is_some(), index == 3);
        let mut builder = RenderFrameBuilder::new(generation, index, views);
        builder.add_image(image);
        builder.add_image(target);
        let frame = builder.build().unwrap();
        let packet = frame
            .packets()
            .iter()
            .find(|p| p.logical_target() == RenderTarget::Image(target.image()))
            .unwrap();
        assert_eq!(packet.views().len(), 1);
        assert_eq!(
            packet
                .view_override::<ResolvedAtmosphere>(id)
                .unwrap()
                .fog
                .unwrap()
                .settings
                .base_height,
            height
        );
        assert_eq!(
            packet
                .view_override::<ResolvedAtmosphere>(id)
                .unwrap()
                .godrays
                .is_some_and(|r| r.enabled),
            index == 1
        );
        packet.finish_submission(app.world_mut().unwrap(), index != 1);
    }
}

#[test]
fn every_two_frames_keeps_refresh_and_reuse_scoped_to_the_split_view_consumer() {
    let mut world = World::new();
    let a = primary_view(world.spawn(Camera::pbr_3d()).id());
    let mut b = primary_view(world.spawn(Camera::pbr_3d()).id());
    b.order = a.order + 1;
    let rig = WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent())
        .unwrap()
        .with_refresh_policy(PlanarReflectionRefreshPolicy::EveryNFrames(2));
    let image = rig.target.image();
    world.spawn((rig, AlwaysRenderPlanarReflection));
    for (frame, refresh) in [true, false, true, true].into_iter().enumerate() {
        let mut views = AdditionalViews::default();
        let (owner, other) = if frame == 3 { (b, a) } else { (a, b) };
        if frame != 3 {
            views.extend(ViewDimension::ThreeD, [a]);
        }
        views.extend(ViewDimension::ThreeD, [b]);
        world.insert_resource(views);
        extract_planar_reflections(&mut world);
        let reflections = world.resource::<WaterPlanarReflections>();
        let output = &reflections.0[&image];
        assert_eq!(output.caches_history(), refresh);
        assert!(output.allows_view(owner.id));
        assert!(!output.allows_view(other.id));
        if refresh {
            reflections
                .history_handle()
                .lock()
                .unwrap()
                .insert_mock_live(image, extent(), owner.id);
        }
    }
}

#[test]
fn standalone_reflection_fog_override_can_suppress_the_scene_baseline() {
    use nara_render_3d::{DayNightCycle3d, fog_for_view};
    let mut app = App::new();
    app.add_plugins(nara_render_3d::Render3dPlugins).unwrap();
    let scene = Fog3d {
        base_height: 45.,
        ..Default::default()
    };
    app.world_mut().unwrap().spawn((
        DayNightCycle3d {
            drive_fog: false,
            ..Default::default()
        },
        scene,
        InheritedVisibility::VISIBLE,
    ));
    app.update().unwrap();
    let world = app.world_mut().unwrap();
    let main = primary_view(world.spawn(Camera::pbr_3d()).id());
    let rig = WaterPlanarReflectionRig3d::create(world, Vec3::ZERO, Vec3::Y, extent()).unwrap();
    let producer = rig.camera_entity;
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    rig.prepare_reflection_view(world, &main, generation, 1)
        .unwrap();
    assert_eq!(fog_for_view(world, producer), Some(scene));
    world
        .entity_mut(producer)
        .insert(PlanarReflectionEnvironmentOverrides {
            fog: true,
            ..Default::default()
        });
    rig.prepare_reflection_view(world, &main, generation, 2)
        .unwrap();
    assert_eq!(fog_for_view(world, producer), None);
    let explicit = Fog3d {
        base_height: 20.,
        ..Default::default()
    };
    world.entity_mut(producer).insert(explicit);
    rig.prepare_reflection_view(world, &main, generation, 3)
        .unwrap();
    assert_eq!(fog_for_view(world, producer), Some(explicit));
}

#[test]
fn cloned_rig_preserves_its_independent_policy() {
    let mut world = World::new();
    let policy = PlanarReflectionRefreshPolicy::EveryNFrames(4);
    let rig = WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent())
        .unwrap()
        .with_refresh_policy(policy);
    let descriptor = rig.clone();
    let mut other = rig.clone();
    other.set_refresh_policy(PlanarReflectionRefreshPolicy::EveryFrame);
    assert_eq!(
        other.refresh_policy(),
        PlanarReflectionRefreshPolicy::EveryFrame
    );
    assert_eq!(rig.refresh_policy(), policy);
    drop(rig);
    drop(other);
    assert_eq!(descriptor.refresh_policy(), policy);
    extract_planar_reflections(&mut world);
    assert!(world.get::<Camera>(descriptor.camera_entity).is_some());
    let camera = descriptor.camera_entity;
    drop(descriptor);
    extract_planar_reflections(&mut world);
    assert!(world.get_entity(camera).is_err());
}

#[test]
fn reflection_camera_has_an_overridable_shadow_budget() {
    use nara_render_3d::CameraShadows3d;
    let mut world = World::new();
    let rig =
        WaterPlanarReflectionRig3d::create(&mut world, Vec3::ZERO, Vec3::Y, extent()).unwrap();
    assert_eq!(
        world.get::<CameraShadows3d>(rig.camera_entity),
        Some(&CameraShadows3d::Reduced {
            max_cascade_resolution: 512,
            local_shadows: false
        })
    );
    world
        .entity_mut(rig.camera_entity)
        .insert(CameraShadows3d::Inherit);
    assert_eq!(
        world.get::<CameraShadows3d>(rig.camera_entity),
        Some(&CameraShadows3d::Inherit)
    );
}
