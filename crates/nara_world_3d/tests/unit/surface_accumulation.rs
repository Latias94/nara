use super::*;
use nara_app::App;
use nara_core::{Affine3A, Vec2, ViewMapping3d};
use nara_ecs::{ChildOf, Disabled};
use nara_render_core::gpu::GpuAllocation;
use nara_scene::spatial::{
    DAffine3, InheritedVisibility, OriginExempt, SpatialAffineOverride, SpatialPlugin, Transform,
};

fn flat_terrain() -> Terrain3d {
    Terrain3d::new(crate::Heightfield3dAsset::flat(4, 4, Vec2::splat(8.0), 0.25).unwrap())
}

#[test]
fn root_anchor_uses_published_affine_and_falls_back_to_the_local_override() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let camera = world.spawn_empty().id();
    let center = Vec3::new(10_000.0, 8.0, -64.0);
    let anchor = world
        .spawn((
            SurfaceAccumulation3d::default(),
            Transform::IDENTITY,
            SpatialAffineOverride(DAffine3::from_translation(center.as_dvec3())),
        ))
        .id();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let next = center + Vec3::X * 4096.0;
    world
        .entity_mut(anchor)
        .insert(SpatialAffineOverride(DAffine3::from_translation(
            next.as_dvec3(),
        )));
    let packet = crate::gpu::test_frame(
        world,
        [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
    );
    let mut producer = SurfaceAccumulationFeature3d::default();
    producer.extract(world, &[&packet]);
    let frame = producer
        .scopes
        .values()
        .next()
        .unwrap()
        .accumulation
        .unwrap();
    assert_eq!(frame.basis, [10_000.0, FALLBACK_HEIGHT, -64.0]);
    assert_eq!(frame.metadata.cascades[0].height_origin_y, FALLBACK_HEIGHT);
    world.entity_mut(anchor).remove::<GlobalTransform>();
    assert_eq!(position(world, anchor), Some(next));
}

#[test]
fn camera_fallback_scopes_share_only_within_the_same_origin_domain() {
    let mut world = World::new();
    world.spawn(SurfaceAccumulation3d::default());
    let relay = world.spawn((OriginExempt, Disabled)).id();
    let cameras = [
        world.spawn_empty().id(),
        world.spawn(ChildOf(relay)).id(),
        world.spawn(ChildOf(relay)).id(),
    ];
    let mapping = ViewMapping3d::new(Mat4::IDENTITY).unwrap();
    let packet = crate::gpu::test_frame(&world, cameras.map(|camera| (camera, mapping)));
    let mut producer = SurfaceAccumulationFeature3d::default();
    producer.extract(&world, &[&packet]);
    assert_eq!(producer.scopes.len(), 2);
    let consumers = |view_id| {
        producer
            .scopes
            .values()
            .find(|field| field.consumers.iter().any(|(id, _)| *id == view_id))
            .unwrap()
            .consumers
            .len()
    };
    for view in packet.views() {
        assert_eq!(
            consumers(view.id),
            if view.camera_entity == cameras[0] {
                1
            } else {
                2
            }
        );
    }
    let bases = |producer: &SurfaceAccumulationFeature3d| {
        producer
            .scopes
            .values()
            .map(|scope| scope.accumulation.unwrap().basis)
            .collect::<Vec<_>>()
    };
    let before = bases(&producer);
    world.insert_resource(WorldOriginOffset3d {
        accumulated_offset: [16.125, 0.0, -1.5],
        generation: 1,
        ..Default::default()
    });
    producer.extract(&world, &[&packet]);
    assert_eq!(bases(&producer), before);
}

#[test]
fn coverage_follows_terrain_motion_when_anchor_and_terrain_use_different_domains() {
    for terrain_exempt in [false, true] {
        for anchor_exempt in [false, true] {
            let mut world = World::new();
            let camera = world.spawn_empty().id();
            let anchor_position = Vec3::new(2.0, 0.0, -1.0);
            let anchor = world
                .spawn((
                    SurfaceAccumulation3d::default(),
                    GlobalTransform::from_transform(Transform::from_translation(anchor_position)),
                ))
                .id();
            let terrain = world
                .spawn((
                    flat_terrain(),
                    GlobalTransform::IDENTITY,
                    InheritedVisibility::VISIBLE,
                ))
                .id();
            if terrain_exempt {
                world.entity_mut(terrain).insert(OriginExempt);
            }
            if anchor_exempt {
                world.entity_mut(anchor).insert(OriginExempt);
            }
            let mut producer = SurfaceAccumulationFeature3d::default();
            let packet = crate::gpu::test_frame(
                &world,
                [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
            );
            producer.extract(&world, &[&packet]);
            let before = producer
                .scopes
                .values()
                .next()
                .unwrap()
                .accumulation
                .unwrap();
            let delta = Vec3::new(16.125, 4.5, -7.75);
            world.insert_resource(WorldOriginOffset3d {
                accumulated_offset: delta.as_dvec3().to_array(),
                generation: 1,
                last_delta: delta,
            });
            for (entity, initial, exempt) in [
                (terrain, Vec3::ZERO, terrain_exempt),
                (anchor, anchor_position, anchor_exempt),
            ] {
                let position = initial - if exempt { Vec3::ZERO } else { delta };
                world
                    .entity_mut(entity)
                    .insert(GlobalTransform::from_transform(
                        Transform::from_translation(position),
                    ));
            }
            producer.extract(&world, &[&packet]);
            let field = producer.scopes.values().next().unwrap();
            let after = field.accumulation.unwrap();
            assert_eq!(after.scope, before.scope);
            let shift = match (terrain_exempt, anchor_exempt) {
                (false, true) => delta,
                (true, false) => -delta,
                _ => Vec3::ZERO,
            };
            assert_eq!(
                after.basis,
                [
                    before.basis[0] + f64::from(shift.x),
                    before.basis[1],
                    before.basis[2] + f64::from(shift.z),
                ]
            );
            assert_eq!(
                field.scene_offset,
                if terrain_exempt {
                    delta.as_dvec3().to_array()
                } else {
                    [0.0; 3]
                }
            );
        }
    }
}

#[test]
fn matrix_only_views_publish_fields_on_contributing_layers() {
    let mut world = World::new();
    let terrain_layers = RenderLayers::layer(2);
    let anchor_layers = RenderLayers::layer(5);
    let camera = world.spawn(terrain_layers).id();
    let anchor_camera = world.spawn(anchor_layers).id();
    let unrelated = world.spawn(RenderLayers::layer(7)).id();
    let mut terrain = flat_terrain();
    terrain.settings.render_layers = terrain_layers;
    world.spawn((
        terrain,
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    let position = Vec3::new(24.0, 5.0, -48.0);
    world.spawn((
        SurfaceAccumulation3d::default(),
        GlobalTransform::from_transform(Transform::from_translation(position)),
        anchor_layers,
    ));
    let matrix = ViewMapping3d::new(Mat4::from_translation(Vec3::X * 400.0)).unwrap();
    let frame = crate::gpu::test_frame(
        &world,
        [
            (camera, matrix),
            (anchor_camera, matrix),
            (unrelated, matrix),
        ],
    );
    let mut producer = SurfaceAccumulationFeature3d::default();
    producer.extract(&world, &[&frame]);
    assert!(producer.scopes.values().any(|s| {
        s.accumulation
            .is_some_and(|a| a.basis == [24.0, 0.25, -48.0])
    }));
    for view in frame.views() {
        let mut metadata = ViewMetadata::default();
        producer.publish_view_metadata(view, &mut metadata);
        let height = metadata.get::<WorldTerrainHeightFieldMetadata>();
        assert_eq!(
            height.map(|height| height.render_layers),
            (view.camera_entity == camera).then_some(terrain_layers)
        );
        let coverage = metadata.get::<WorldAccumulationFieldMetadata>();
        assert_eq!(
            coverage.map(|field| field.render_layers),
            (view.camera_entity != unrelated).then_some(if view.camera_entity == camera {
                terrain_layers.union(anchor_layers)
            } else {
                anchor_layers
            })
        );
    }
}

#[test]
fn static_height_export_reuses_only_the_same_live_content() {
    let surface = Surface::new(
        Entity::PLACEHOLDER,
        HeightSource::from(&flat_terrain()),
        Affine3A::IDENTITY,
    )
    .unwrap();
    let build = || HeightFrame::new(&surface).unwrap();
    let confirmed = build().key();
    let lease = GpuAllocation::default();
    let id = lease.id();
    let reusable = |next: &HeightFrame| next.key().reuses(confirmed, id, None);
    assert!(reusable(&build()));
    let mut next = build();
    next.transform[9] = 1.0f32.to_bits();
    assert!(!reusable(&next));
    assert!(!build().key().reuses(confirmed, id, Some(next.key())));
    let mut next = build();
    next.asset = flat_terrain().heightfield;
    assert!(!reusable(&next));
    let mut next = build();
    next.metadata.bounds.min_xz[0] += 1.0;
    assert!(!reusable(&next));
    let mut next = build();
    next.extent.width *= 2;
    assert!(!reusable(&next));
    drop(lease);
    assert!(!reusable(&build()));
}

#[test]
fn height_ray_and_metadata_share_submeter_center_at_large_translation() {
    let surface = Surface::new(
        Entity::PLACEHOLDER,
        HeightSource::from(&flat_terrain()),
        Affine3A::from_translation(Vec3::Y * 8_388_608.0),
    )
    .unwrap();
    let frame = HeightFrame::new(&surface).unwrap();
    assert_eq!(frame.metadata.bounds.height_origin_y, 8_388_608.25);
    let local_from_world = Mat4::from_cols_array_2d(&frame.params.local_from_world);
    assert_eq!(
        local_from_world.transform_point3(Vec3::ZERO),
        Vec3::Y * 0.25
    );
}

#[test]
fn sources_respect_field_layers_with_and_without_interactor_snapshots() {
    let mut world = World::new();
    let field_layers = RenderLayers::layer(2);
    let other_layers = RenderLayers::layer(7);
    let mut spawn_sources = |layers| {
        world
            .spawn((
                SurfaceAccumulationShelter3d::default(),
                SurfaceAccumulationWarmSource3d::default(),
                WorldInteractor3d::default(),
                GlobalTransform::IDENTITY,
                layers,
            ))
            .id()
    };
    let included = spawn_sources(field_layers);
    spawn_sources(other_layers);

    let mut sources = Vec::new();
    SourceQueries::default().capture_sources(&world, [0.0; 3], field_layers, 1.0, &mut sources);
    assert_eq!(
        sources
            .iter()
            .map(|source| source.params[3])
            .collect::<Vec<_>>(),
        [0.0, 1.0, 2.0]
    );

    let mut state = WorldInteractorState3d::default();
    let mut query = world.query::<(
        Entity,
        &WorldInteractor3d,
        &GlobalTransform,
        Option<&RenderLayers>,
    )>();
    state.extract_layered(1.0, WorldOriginOffset3d::default(), query.iter(&world));
    world.insert_resource(state);
    world.entity_mut(included).insert(other_layers);
    sources.clear();
    SourceQueries::default().capture_sources(&world, [0.0; 3], field_layers, 1.0, &mut sources);
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].params[3], 2.0);
}

#[test]
fn directed_accumulation_anchors_shelters_and_heat_restore_canonical_together() {
    let mut world = World::new();
    let entity = world
        .spawn((
            SurfaceAccumulation3d::default(),
            SurfaceAccumulationShelter3d::default(),
            SurfaceAccumulationWarmSource3d::default(),
            GlobalTransform::from_transform(Transform::from_xyz(100.0, 0.0, 0.0)),
        ))
        .id();
    let mut poses = CameraPresentationPoses::default();
    poses.insert_pose(entity, Affine3A::from_translation(Vec3::X * 20.0));
    world.insert_resource(poses);
    let mut sources = Vec::new();
    for expected in [20.0, 100.0] {
        sources.clear();
        SourceQueries::default().capture_sources(
            &world,
            [0.0; 3],
            RenderLayers::default(),
            0.02,
            &mut sources,
        );
        assert_eq!(position(&world, entity), Some(Vec3::X * expected));
        assert_eq!(sources.len(), 2);
        assert_eq!(
            Mat4::from_cols_array_2d(&sources[0].local_from_field)
                .transform_point3(Vec3::ZERO)
                .x,
            -expected
        );
        assert_eq!(sources[1].shape[0], expected);
        assert_eq!(
            world
                .get::<GlobalTransform>(entity)
                .unwrap()
                .translation()
                .x,
            100.0
        );
        world
            .resource_mut::<CameraPresentationPoses>()
            .clear_poses();
    }
}

#[test]
fn no_terrain_height_and_heat_stay_at_the_same_absolute_height_after_rebase() {
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let anchor = world
        .spawn((SurfaceAccumulation3d::default(), GlobalTransform::IDENTITY))
        .id();
    let heat_pose =
        |height| GlobalTransform::from_transform(Transform::from_translation(Vec3::Y * height));
    let heat = world
        .spawn((SurfaceAccumulationWarmSource3d::default(), heat_pose(0.25)))
        .id();
    let frame = crate::gpu::test_frame(
        &world,
        [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
    );
    let mut producer = SurfaceAccumulationFeature3d::default();
    producer.extract(&world, &[&frame]);
    let before = producer
        .scopes
        .values()
        .next()
        .unwrap()
        .accumulation
        .unwrap();
    let source = producer.scopes.values().next().unwrap().sources[0].shape;
    assert_eq!(source[1], 0.25);

    world.insert_resource(WorldOriginOffset3d {
        accumulated_offset: [0.0, 4096.0, 0.0],
        ..Default::default()
    });
    world.entity_mut(anchor).insert(heat_pose(-4096.0));
    world.entity_mut(heat).insert(heat_pose(-4095.75));
    producer.extract(&world, &[&frame]);
    let after = producer
        .scopes
        .values()
        .next()
        .unwrap()
        .accumulation
        .unwrap();
    assert_eq!(before.basis, after.basis);
    assert_eq!(after.basis[1], 0.0);
    assert_eq!(
        producer.scopes.values().next().unwrap().sources[0].shape,
        source
    );
}

#[test]
fn allocation_snapshots_survive_cache_clear_until_their_allocation_or_world_retires() {
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    world.spawn(SurfaceAccumulation3d::default());
    let frame = crate::gpu::test_frame(
        &world,
        [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
    );
    let mut producer = SurfaceAccumulationFeature3d::default();
    producer.extract(&world, &[&frame]);
    let captured = producer
        .scopes
        .values()
        .next()
        .unwrap()
        .accumulation
        .unwrap();
    let allocation = GpuAllocation::default();
    let id = allocation.id();
    producer.history.snapshots.insert(id, captured);
    producer.clear_caches();
    producer.extract(&world, &[&frame]);
    assert_eq!(producer.history.snapshots[&id].basis, captured.basis);

    drop(allocation);
    producer.extract(&world, &[&frame]);
    assert!(producer.history.snapshots.is_empty());

    let allocation = GpuAllocation::default();
    producer.history.snapshots.insert(allocation.id(), captured);
    producer.extract(&World::new(), &[]);
    assert!(producer.history.snapshots.is_empty());
}

#[test]
fn gl_padding_applies_to_coverage_arrays_only() {
    let extent = Extent2d::new(32, 32).unwrap();
    for (count, physical) in [(None, 1), (Some(1), 2), (Some(6), 7), (Some(12), 13)] {
        let descriptor = field_descriptor(extent, count, Some(wgpu::Backend::Gl));
        assert_eq!(descriptor.size.depth_or_array_layers, physical);
        assert_eq!(
            descriptor.view_dimension == Some(wgpu::TextureViewDimension::D2Array),
            count.is_some()
        );
    }
}
