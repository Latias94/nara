use super::*;

#[test]
fn webgpu_core_hydrology_layout() {
    nara_render_core::gpu::adapter_matrix::check(
        nara_render_core::gpu::PipelineTarget::Compute,
        &[&hydrology_layout_entries()],
        (1, 1),
        "Restricted-1",
    );
    nara_render_3d::assert_webgpu_core_layout(
        "Hydrology field",
        &[&super::hydrology_layout_entries()],
    );
}

#[test]
fn ocean_field_covers_matrix_only_cameras_independently_of_view_order() {
    use nara_core::{Mat4, ViewMapping3d};
    use nara_scene::spatial::InheritedVisibility;

    let mut world = World::new();
    let layers = RenderLayers::layer(5);
    world.spawn((
        Water3d {
            infinite_ocean: true,
            render_layers: layers,
            ..Default::default()
        },
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let views = [0.0, 300.0].map(|x| {
        (
            world.spawn((layers, GlobalTransform::IDENTITY)).id(),
            ViewMapping3d::new(Mat4::from_translation(-Vec3::X * x)).unwrap(),
        )
    });
    let unrelated = (
        world.spawn(RenderLayers::layer(2)).id(),
        ViewMapping3d::new(Mat4::from_translation(-Vec3::X * 50_000.0)).unwrap(),
    );
    let mut feature = HydrologyFeature3d::default();
    for [a, b] in [views, [views[1], views[0]]] {
        let frame = crate::gpu::test_frame(&world, [a, b, unrelated]);
        feature.extract(&world, &[&frame]);
        feature.clear_caches();
        for view in frame.views() {
            let mut metadata = ViewMetadata::default();
            feature.publish_view_metadata(view, &mut metadata);
            let actual = metadata.get::<WorldHydrologyFieldMetadata>();
            if view.camera_entity == unrelated.0 {
                assert!(actual.is_none());
            } else {
                let actual = actual.unwrap();
                assert_eq!(actual.render_layers, layers);
                assert_eq!(actual.bounds.min_xz, [-128.0, -128.0]);
                assert_eq!(actual.bounds.extent_xz, [556.0, 256.0]);
            }
        }
    }
    let distant = [[-4000.0, 0.0, 0.0], [8000.0, 0.0, 0.0]];
    assert_eq!(ocean_bounds(distant), [[976.0, -128.0], [3024.0, 128.0]]);
}

#[test]
fn world_field_scope_preserves_disjoint_and_excluded_hydrology_in_either_order() {
    use nara_core::{Mat4, ViewMapping3d};
    use nara_render_3d::CameraEntityExclusions3d;
    use std::collections::HashSet;

    let mut world = World::new();
    let river_layers = RenderLayers::layer(3);
    let water_layers = RenderLayers::layer(5);
    let both = river_layers.union(water_layers);
    world.spawn(River3d {
        render_layers: river_layers,
        ..Default::default()
    });
    let water = world
        .spawn((
            Water3d {
                render_layers: water_layers,
                ..Default::default()
            },
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let mapping = ViewMapping3d::new(Mat4::IDENTITY).unwrap();
    let [river_camera, water_camera, combined_camera] =
        [river_layers, water_layers, both].map(|layers| (world.spawn(layers).id(), mapping));
    let excluded_camera = (
        world
            .spawn((both, CameraEntityExclusions3d(HashSet::from([water]))))
            .id(),
        mapping,
    );
    let mut feature = HydrologyFeature3d::default();

    let frame = crate::gpu::test_frame(
        &world,
        [river_camera, water_camera, combined_camera, excluded_camera],
    );
    feature.extract(&world, &[&frame]);
    for view in frame.views() {
        let mut metadata = ViewMetadata::default();
        feature.publish_view_metadata(view, &mut metadata);
        assert_eq!(
            metadata
                .get::<WorldHydrologyFieldMetadata>()
                .map(|field| field.render_layers),
            Some(if view.camera_entity == combined_camera.0 {
                both
            } else if view.camera_entity == water_camera.0 {
                water_layers
            } else {
                river_layers
            }),
        );
    }

    let mut expected = None;
    for cameras in [[river_camera, water_camera], [water_camera, river_camera]] {
        let disjoint = crate::gpu::test_frame(&world, cameras);
        feature.extract(&world, &[&disjoint]);
        let keys: Vec<_> = feature.scopes.keys().copied().collect();
        assert_eq!(keys.len(), 2);
        assert_eq!(expected.get_or_insert(keys.clone()), &keys);
        for view in disjoint.views() {
            let mut metadata = ViewMetadata::default();
            feature.publish_view_metadata(view, &mut metadata);
            assert_eq!(
                metadata
                    .get::<WorldHydrologyFieldMetadata>()
                    .unwrap()
                    .render_layers,
                RenderLayers::from_mask(view.view_layers)
            );
        }
    }
    let river_only = crate::gpu::test_frame(&world, [river_camera]);
    feature.extract(&world, &[&river_only]);
    let mut metadata = ViewMetadata::default();
    feature.publish_view_metadata(&river_only.views()[0], &mut metadata);
    assert_eq!(
        metadata
            .get::<WorldHydrologyFieldMetadata>()
            .unwrap()
            .render_layers,
        river_layers
    );
}

#[test]
fn hydrology_fingerprint_tracks_effective_freeze_only() {
    let mut scope = HydrologyScope::default();
    let water = Water3d {
        size: Vec2::splat(4.0),
        ..Default::default()
    };
    let mut rebuild = |frame| {
        scope.rebuild(
            vec![],
            vec![(
                Entity::PLACEHOLDER,
                &water,
                GlobalTransform::IDENTITY,
                false,
            )],
            frame,
            WorldOriginOffset3d::default(),
        );
        let sample = scope.field.sample_mean_water([1.75, 0.0, 0.0]).unwrap();
        (scope.content.unwrap().fingerprint, sample.ice_thickness)
    };
    let mut frame = EnvironmentFrame3d {
        temperature_c: 2.0,
        ..Default::default()
    };
    let warm = rebuild(frame);
    assert_eq!(warm.1, 0.0);
    frame.cyclic_phase = 0.75;
    frame.climate_weights = [0.0, 0.0, 1.0, 0.0];
    frame.temperature_c = 31.0;
    frame.surface_targets.frost = 1.0;
    assert_eq!(rebuild(frame), warm);
    frame.temperature_c = -12.0;
    let frozen = rebuild(frame);
    assert_ne!(warm.0, frozen.0);
    assert!(frozen.1 > 0.0);
    frame.temperature_c = -30.0;
    assert_eq!(rebuild(frame), frozen);
}

#[test]
fn ocean_tide_changes_metadata_but_not_relative_texels() {
    use nara_scene::spatial::Transform;
    let ocean = Water3d {
        infinite_ocean: true,
        ..Default::default()
    };
    let mut scope = HydrologyScope::default();
    let mut rebuild = |water: &Water3d, pose: Transform, second: bool| {
        let transform = GlobalTransform::from_transform(pose);
        let mut bodies = vec![(Entity::PLACEHOLDER, water, transform, false)];
        if second {
            bodies.push((
                Entity::PLACEHOLDER,
                &ocean,
                GlobalTransform::IDENTITY,
                false,
            ));
        }
        scope.rebuild(
            vec![],
            bodies,
            EnvironmentFrame3d::default(),
            WorldOriginOffset3d::default(),
        );
        let content = scope.content.unwrap();
        if let TextureContent::Uniform(bits) = content.fingerprint {
            for i in 0..SIDE * SIDE {
                assert_eq!(
                    scope.texel(content.metadata.bounds, i),
                    Some(bits.map(f32::from_bits))
                );
            }
        }
        content
    };
    let pose = Transform::from_translation(Vec3::Y * 4.0);
    let low = rebuild(&ocean, Transform::default(), false);
    let high = rebuild(&ocean, pose, false);
    assert!(matches!(low.fingerprint, TextureContent::Uniform(_)));
    assert_eq!(low.fingerprint, high.fingerprint);
    assert_eq!(high.metadata.bounds.height_origin_y, 4.0);
    let tilted = Transform {
        rotation: nara_core::Quat::from_rotation_x(0.2),
        ..pose
    };
    for content in [
        rebuild(&ocean, tilted, false),
        rebuild(&Water3d::default(), pose, false),
        rebuild(&ocean, pose, true),
    ] {
        assert!(matches!(content.fingerprint, TextureContent::Sampled(_)));
    }
}

#[test]
fn ocean_bounds_snap_on_both_axes() {
    let at = |x| ocean_bounds([[x, 9.0, -x]]);
    assert_eq!(at(0.0), at(0.49));
    assert_eq!(at(0.51), [[-127.0, -129.0], [129.0, 127.0]]);
}

#[test]
fn mean_water_bounds_preserve_rotated_rebased_edges_and_unbounded_oceans() {
    use nara_core::Affine3A;
    let mut body = HydrologyWaterBody3d {
        water: Water3d {
            size: Vec2::new(12.0, 2.0),
            ..Default::default()
        },
        world_from_local: Affine3A::from_rotation_y(0.8),
        origin_offset: [1e9, 0.0, -1e9],
        seconds: 0.0,
        wind: None,
    };
    let mut field = HydrologyField3d::default();
    field.rebuild([], [body], EnvironmentFrame3d::default());
    let point = body
        .world_from_local
        .transform_point3(Vec3::new(-5.99, 0.0, 0.99));
    let world = [1e9 + f64::from(point.x), 0.0, -1e9 + f64::from(point.z)];
    assert!(field.sample_mean_water(world).is_some());
    assert!(field.sample_mean_water([0.0; 3]).is_none());
    body.water.infinite_ocean = true;
    field.rebuild([], [body], EnvironmentFrame3d::default());
    assert!(field.sample_mean_water([0.0; 3]).is_some());
}

#[test]
fn ocean_field_tracks_water_sampling_for_rebased_and_inherited_cameras() {
    use nara_core::{Mat4, ViewMapping3d};
    use nara_scene::spatial::OriginExempt;
    let mut world = World::new();
    world.spawn((
        Water3d {
            infinite_ocean: true,
            ..Default::default()
        },
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let normal = world.spawn_empty().id();
    let exempt = world.spawn(OriginExempt).id();
    let mut feature = HydrologyFeature3d::default();
    for (parent, is_exempt) in [(normal, false), (exempt, true)] {
        let inherited = world
            .spawn(nara_render_3d::PbrViewInheritance {
                consumer: RenderViewId::try_acquire().unwrap(),
                camera: parent,
                override_fog: false,
            })
            .id();
        for camera in [parent, inherited] {
            for shift in [0., 1000.] {
                let local_x = if is_exempt { 32. } else { 32. - shift };
                let mapping =
                    ViewMapping3d::new(Mat4::from_translation(-Vec3::X * local_x)).unwrap();
                let frame = crate::gpu::test_frame(&world, [(camera, mapping)])
                    .with_world_origin_offset([f64::from(shift), 0., 0.]);
                feature.extract(&world, &[&frame]);
                let mut metadata = ViewMetadata::default();
                feature.publish_view_metadata(&frame.views()[0], &mut metadata);
                let bounds = metadata
                    .get::<WorldHydrologyFieldMetadata>()
                    .unwrap()
                    .bounds;
                assert_eq!(bounds.min_xz, [-96., -128.]);
                assert_eq!(bounds.extent_xz, [256., 256.]);
            }
        }
    }
}

#[test]
fn rotated_water_keeps_its_sampling_fingerprint_on_rebase() {
    let mut scope = HydrologyScope::default();
    let water = Water3d {
        size: Vec2::new(3., 7.),
        ..Default::default()
    };
    let mut fingerprint = |shift: f32, generation| {
        let pose = nara_core::Affine3A::from_rotation_translation(
            nara_core::Quat::from_rotation_y(0.43),
            Vec3::new(17. - shift, 1., 3.),
        );
        scope.rebuild(
            vec![],
            vec![(
                Entity::PLACEHOLDER,
                &water,
                GlobalTransform::from_affine(pose),
                false,
            )],
            EnvironmentFrame3d::default(),
            WorldOriginOffset3d {
                accumulated_offset: [f64::from(shift), 0., 0.],
                generation,
                ..Default::default()
            },
        );
        let content = scope.content.unwrap();
        (content.sources, content.fingerprint)
    };
    assert_eq!(fingerprint(0., 0), fingerprint(8192., 1));
}

#[test]
fn exclusion_motion_invalidates_flat_ocean_texels() {
    use nara_core::{Mat4, ViewMapping3d};
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    world.spawn((
        Water3d {
            infinite_ocean: true,
            ..Default::default()
        },
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let volume = world
        .spawn((
            crate::WaterExclusion3d::default(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            nara_scene::spatial::Visibility::Visible,
        ))
        .id();
    let frame = crate::gpu::test_frame(
        &world,
        [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
    );
    let mut feature = HydrologyFeature3d::default();
    let mut probe = |world: &World| {
        feature.extract(world, &[&frame]);
        let scope = feature.scopes.values().next().unwrap();
        (
            scope.field.sample_mean_water([0.; 3]).is_some(),
            scope.content.unwrap().fingerprint,
        )
    };
    let dry = probe(&world);
    assert!(!dry.0);
    let mut poses = nara_render_data::CameraPresentationPoses::default();
    poses.insert_pose(volume, nara_core::Affine3A::from_translation(Vec3::X * 8.));
    world.insert_resource(poses);
    let wet = probe(&world);
    assert!(wet.0);
    assert_ne!(dry.1, wet.1);
}

#[test]
fn hydrology_tracks_freeze_across_environment_ticks() {
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    world.spawn((
        Water3d {
            size: Vec2::splat(4.),
            ..Default::default()
        },
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let frame = crate::gpu::test_frame(
        &world,
        [(
            camera,
            nara_core::ViewMapping3d::new(nara_core::Mat4::IDENTITY).unwrap(),
        )],
    );
    let mut feature = HydrologyFeature3d::default();
    let mut warm = EnvironmentFrame3d {
        temperature_c: 10.,
        ..Default::default()
    };
    warm.surface_targets.frost = 1.;
    world.insert_resource(nara_scene::EnvironmentHistory3d::new(warm));
    for (tick, temperature_c) in [10., -12., 10.].into_iter().enumerate() {
        world.insert_resource(nara_app::VirtualTime {
            elapsed: std::time::Duration::from_secs(tick as u64),
            ..Default::default()
        });
        world
            .resource_mut::<nara_scene::EnvironmentHistory3d>()
            .advance_with(
                EnvironmentFrame3d {
                    temperature_c,
                    ..warm
                },
                1.,
            );
        feature.extract(&world, &[&frame]);
        let water = feature
            .scopes
            .values()
            .next()
            .unwrap()
            .field
            .sample_mean_water([1.75, 0., 0.])
            .unwrap();
        assert_eq!(water.ice_thickness > 0., temperature_c < 0.);
    }
}
