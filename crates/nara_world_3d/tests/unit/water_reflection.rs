use nara_render_3d::{Projection3d, RenderFeature3d};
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
    world.spawn(Camera3d::default());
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
    use nara_scene::spatial::Transform;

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
    let pose = Transform::from_translation(Vec3::new(0., 3., 6.))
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
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let owner = world.spawn(rig).id();
    let mut away = main;
    let pose = nara_scene::spatial::Transform::from_xyz(0.0, 3.0, 6.0)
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

fn view_at(camera: Entity, eye: Vec3, look_at: Vec3, fov_y: f32) -> ExtractedView {
    let viewport = ViewportRect::from_extent(extent()).unwrap();
    let pose = nara_scene::spatial::Transform::from_translation(eye)
        .try_looking_at(look_at, Vec3::Y)
        .unwrap()
        .affine()
        .into();
    let mapping = Projection3d::Perspective {
        fov_y,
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
            .insert_mock_live(image, extent);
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
    let camera = world.spawn(Camera3d::default()).id();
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
        let camera = world.spawn(Camera3d::default()).id();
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
    }
}

#[test]
fn every_n_frames_forces_immediate_refresh_on_plane_resize_camera_jump_cut_and_history_loss() {
    let mut world = World::new();
    let camera = world.spawn(Camera3d::default()).id();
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
    world
        .resource::<WaterPlanarReflections>()
        .history_handle()
        .lock()
        .unwrap()
        .clear();
    assert_eq!(
        extract_with_mock_publish(&mut world, jumped, image, Some(resized)),
        2
    );
}
