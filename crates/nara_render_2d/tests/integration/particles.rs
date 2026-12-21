use std::{f32::consts::FRAC_PI_2, time::Duration};

use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet, RuntimeTimeSettings};
use nara_asset::allocate_anonymous_handle;
use nara_core::{Color, Vec2};
use nara_ecs::schedule::IntoScheduleConfigs;
use nara_ecs::{Entity, Query, Res};
use nara_render_2d::camera::ParallaxLayer2d;
use nara_render_2d::material::AlphaMode;
use nara_render_2d::particles::{
    EmissionShape2d, ParticleClock2d, ParticleEmitter2d, ParticleEmitterConfig,
    ParticleEmitterError, ParticleEmitterState2d, ParticlePlugin, ParticleRenderInstance,
};
use nara_render_2d::sprite::TextureRegion;
use nara_scene::spatial::{ChildOf, GlobalTransform, SpatialPlugin, Transform};

fn particle_app() -> App {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, ParticlePlugin)).unwrap();
    app
}

fn spawn_emitter(app: &mut App, config: ParticleEmitterConfig) -> Entity {
    app.world_mut()
        .unwrap()
        .spawn(ParticleEmitter2d::new(config).unwrap())
        .id()
}

fn instances(app: &App, entity: Entity) -> impl ExactSizeIterator<Item = ParticleRenderInstance> {
    let world = app.world();
    let emitter = world.get::<ParticleEmitter2d>(entity).unwrap();
    let state = world.get::<ParticleEmitterState2d>(entity).unwrap();
    let global = world.get::<GlobalTransform>(entity).unwrap();
    state.render_instances(emitter, global)
}

#[test]
fn origin_shift_rebases_paused_and_disabled_particles_and_their_birth_anchors() {
    use nara_ecs::bevy_ecs::entity_disabling::Disabled;
    use nara_scene::spatial::{FloatingOrigin3d, OriginExempt, WorldOriginOffset3d};

    let mut app = particle_app();
    let world = app.world_mut().unwrap();
    let root = world.spawn(Transform::from_xy(2048.0, 0.0)).id();
    let relay = world.spawn((OriginExempt,)).id();
    let spawn = |world: &mut nara_ecs::World, parent| {
        world
            .spawn((
                ParticleEmitter2d::new(ParticleEmitterConfig {
                    burst: 1,
                    ..Default::default()
                })
                .unwrap(),
                Transform::from_xy(1.0, 0.0),
                ParallaxLayer2d {
                    offset: Vec2::new(3.0, 0.0),
                    ..Default::default()
                },
                ChildOf(parent),
            ))
            .id()
    };
    let movable = spawn(world, root);
    let exempt = spawn(world, relay);
    let tick = Duration::from_millis(10);
    app.step_fixed(tick).unwrap();
    let world = app.world_mut().unwrap();
    world
        .get_mut::<ParticleEmitterState2d>(movable)
        .unwrap()
        .pause();
    world.entity_mut(movable).insert(Disabled);
    world.spawn((FloatingOrigin3d, Transform::from_xy(2048.0, 0.0)));
    app.step_fixed(tick).unwrap();
    assert_eq!(app.world().resource::<WorldOriginOffset3d>().generation, 1);
    app.world_mut()
        .unwrap()
        .entity_mut(movable)
        .remove::<Disabled>();
    for entity in [movable, exempt] {
        let particle = instances(&app, entity).next().unwrap();
        assert_eq!(particle.world_center, Vec2::X);
        assert_eq!(
            particle
                .parallax_anchor()
                .unwrap()
                .place(particle.world_center, Vec2::ZERO),
            Vec2::X * 3.0
        );
    }
}

#[test]
fn installing_particle_plugin_after_an_emitter_was_spawned_reports_setup_failure() {
    use nara_app::{AddPluginsError, PluginError};
    use nara_render_2d::particles::PARTICLE_PLUGIN_ID;

    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    app.world_mut().unwrap().spawn(ParticleEmitter2d::default());
    let Err(AddPluginsError::Plugin(error)) = app.add_plugin(ParticlePlugin) else {
        panic!("late particle plugin installation should fail");
    };
    let PluginError::SetupFailed { plugin, message } = error.error() else {
        panic!("unexpected plugin error: {error}");
    };
    assert_eq!(*plugin, PARTICLE_PLUGIN_ID);
    assert!(message.contains("ParticleEmitter2d"));
    assert!(message.contains("ParticleEmitterState2d"));
    assert!(message.to_lowercase().contains("archetype"));
}

#[test]
fn replacing_a_removed_emitter_restarts_its_burst_rng_and_playback() {
    let mut app = particle_app();
    let emitter = ParticleEmitter2d::new(ParticleEmitterConfig {
        burst: 2,
        speed_range: (1.0..=10.0).into(),
        ..Default::default()
    })
    .unwrap();
    let entity = app.world_mut().unwrap().spawn(emitter.clone()).id();
    let tick = Duration::from_millis(10);
    app.step_fixed(tick).unwrap();
    assert_eq!(instances(&app, entity).len(), 2);
    let world = app.world_mut().unwrap();
    let mut state = world.get_mut::<ParticleEmitterState2d>(entity).unwrap();
    state.pause();
    state.burst(13);
    let location = Transform::from_xy(100.0, -30.0);
    world
        .entity_mut(entity)
        .remove::<ParticleEmitter2d>()
        .insert((location, emitter.clone()));
    let fresh = world.spawn((emitter, location)).id();
    app.step_fixed(tick).unwrap();
    assert_eq!(instances(&app, entity).len(), 2);
    assert_eq!(
        instances(&app, entity).collect::<Vec<_>>(),
        instances(&app, fresh).collect::<Vec<_>>()
    );
    app.step_fixed(tick).unwrap();
    assert_eq!(
        instances(&app, entity).collect::<Vec<_>>(),
        instances(&app, fresh).collect::<Vec<_>>()
    );
}

#[test]
fn reserved_particle_image_is_requested_and_becomes_resident() {
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, AssetServer, Assets, NpakEntryKind,
        RuntimeAssetMode, RuntimeAssetSource,
        image::{ImageAsset, ImageAssetLoader, ImageColorSpace, ImageExtent, ImageFormat},
        source::{MemoryAssetSource, asset_id_path},
    };
    use std::time::Instant;

    let id = "5a254b7e-9e12-4eb6-b41b-12464c673c81".parse().unwrap();
    let reference = AssetProductRef::primary(id);
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255; 4],
    )
    .unwrap();
    let mut source = MemoryAssetSource::new();
    source
        .insert(&asset_id_path(id), image.encode_cooked().unwrap())
        .unwrap();
    let mut app = particle_app();
    app.add_plugin(AssetPlugin)
        .unwrap()
        .register_asset_loader(ImageAssetLoader)
        .unwrap()
        .set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
            RuntimeAssetMode::Cooked,
            source,
            [(id, NpakEntryKind::Image)],
        ))
        .unwrap();
    let handle = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .reserve_product::<ImageAsset>(reference)
        .unwrap();
    let entity = spawn_emitter(
        &mut app,
        ParticleEmitterConfig {
            burst: 1,
            clock: ParticleClock2d::Virtual,
            texture: Some(reference),
            ..Default::default()
        },
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while app
        .world()
        .resource::<Assets<ImageAsset>>()
        .get(handle)
        .is_none()
    {
        assert!(
            Instant::now() < deadline,
            "reserved particle image never loaded"
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        std::thread::yield_now();
    }
    app.update_with_delta(Duration::from_millis(16)).unwrap();
    assert_eq!(
        instances(&app, entity).next().unwrap().texture,
        Some(handle)
    );
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn completed_segment_prefetch_recovers_particle_images_on_the_same_handle() {
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetProductRef, AssetServer, AssetStates, Assets, LoadState,
        NpakEntryKind, RuntimeAssetSource, SegmentBudgetConfig, SegmentCancellation, SegmentError,
        SegmentGet, SegmentHttpResponse, SegmentSink, SegmentTransport, SegmentedAssetBackend,
        cooked::{
            AssetBuildManifest, AssetSegmentDescriptor, AssetSegmentProduct, NpakCompression,
            NpakInput, SegmentId, encode_npak,
        },
        image::{ImageAsset, ImageAssetLoader, ImageColorSpace, ImageExtent, ImageFormat},
    };
    use std::{
        future::Future,
        task::{Context, Poll, Waker},
        time::Instant,
    };

    struct PackTransport(Vec<u8>);

    impl SegmentTransport for PackTransport {
        fn get(
            &self,
            request: SegmentGet,
            sink: SegmentSink,
        ) -> Result<Box<dyn Send + Sync>, SegmentError> {
            assert_eq!(request.segment, SegmentId(1));
            sink.response(SegmentHttpResponse::Full)?;
            for chunk in self.0.chunks(request.max_chunk_bytes) {
                sink.push(chunk)?;
            }
            sink.complete(Ok(()));
            Ok(Box::new(()))
        }
    }

    let reference =
        AssetProductRef::primary("5a254b7e-9e12-4eb6-b41b-12464c673c82".parse().unwrap());
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255, 64, 0, 255],
    )
    .unwrap();
    let bytes = image.encode_cooked().unwrap();
    let pack = encode_npak(&[NpakInput::for_product(
        reference,
        NpakEntryKind::Image,
        &bytes,
        NpakCompression::None,
    )])
    .unwrap();
    let descriptor = |bytes: &[u8], product_count| AssetSegmentDescriptor {
        byte_len: bytes.len() as u64,
        digest: blake3::hash(bytes),
        product_count,
        dependencies: Vec::new(),
    };
    let manifest = AssetBuildManifest::new(
        descriptor(&encode_npak(&[]).unwrap(), 0),
        vec![descriptor(&pack, 1)],
        [(
            reference,
            AssetSegmentProduct {
                segment: SegmentId(1),
                kind: NpakEntryKind::Image,
            },
        )]
        .into(),
    )
    .unwrap();
    let backend = SegmentedAssetBackend::new(
        manifest,
        PackTransport(pack),
        SegmentBudgetConfig::default(),
    );
    let mut app = particle_app();
    app.add_plugin(AssetPlugin)
        .unwrap()
        .register_asset_loader(ImageAssetLoader)
        .unwrap()
        .set_asset_source(RuntimeAssetSource::new(backend))
        .unwrap();
    let handle = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .reserve_product::<ImageAsset>(reference)
        .unwrap();
    let emitters = [(); 2].map(|()| {
        spawn_emitter(
            &mut app,
            ParticleEmitterConfig {
                burst: 1,
                clock: ParticleClock2d::Virtual,
                texture: Some(reference),
                ..Default::default()
            },
        )
    });

    app.update_with_delta(Duration::from_millis(16)).unwrap();
    let load_state = |app: &App| {
        app.world()
            .resource::<AssetStates>()
            .state(handle.id())
            .map(|state| state.load_state().clone())
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let deferred = Some(LoadState::NotResident { reference });
    while load_state(&app) != deferred {
        assert!(
            Instant::now() < deadline,
            "particle image did not defer its load"
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        std::thread::yield_now();
    }
    assert!(
        app.world()
            .resource::<Assets<ImageAsset>>()
            .get(handle)
            .is_none()
    );

    let mut prefetch = std::pin::pin!(
        app.world()
            .resource::<AssetServer>()
            .prefetch_product(reference, SegmentCancellation::default())
    );
    assert!(matches!(
        prefetch
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Ok(()))
    ));
    assert_eq!(load_state(&app), deferred);
    let deadline = Instant::now() + Duration::from_secs(5);
    while load_state(&app) != Some(LoadState::Loaded) {
        assert!(
            Instant::now() < deadline,
            "prefetched particle image did not load"
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        std::thread::yield_now();
    }
    assert_eq!(
        app.world().resource::<Assets<ImageAsset>>().get(handle),
        Some(&image)
    );
    for emitter in emitters {
        assert_eq!(
            instances(&app, emitter).next().unwrap().texture,
            Some(handle)
        );
    }
}

#[test]
fn equal_seeds_replay_identically_across_expiry_and_pool_reuse() {
    let mut app = particle_app();
    let config = ParticleEmitterConfig {
        max_particles: 8,
        rate: 14.0,
        burst: 3,
        lifetime_range: (0.2..=0.8).into(),
        speed_range: (5.0..=20.0).into(),
        angle_range: (-1.3..=2.0).into(),
        gravity: Vec2::new(0.0, -3.0),
        size_over_life: [4.0, 1.0].into(),
        seed: 0,
        ..Default::default()
    };
    let a = spawn_emitter(&mut app, config.clone());
    let b = spawn_emitter(&mut app, config.clone());
    let different = spawn_emitter(&mut app, ParticleEmitterConfig { seed: 1, ..config });

    for tick in 0..24 {
        app.step_fixed(Duration::from_millis(50)).unwrap();
        let a = instances(&app, a).collect::<Vec<_>>();
        assert_eq!(a, instances(&app, b).collect::<Vec<_>>());
        if tick == 1 {
            assert_ne!(a, instances(&app, different).collect::<Vec<_>>());
        }
    }
}

#[test]
fn full_pool_drops_excess_emissions_and_reuses_expired_slots() {
    let mut app = particle_app();
    let entity = spawn_emitter(
        &mut app,
        ParticleEmitterConfig {
            max_particles: 3,
            rate: f32::MAX,
            burst: u32::MAX,
            lifetime_range: (0.5..=0.5).into(),
            ..Default::default()
        },
    );
    let tick = Duration::from_millis(250);
    assert_eq!(instances(&app, entity).len(), 0);

    app.step_fixed(tick).unwrap();
    assert_eq!(instances(&app, entity).len(), 3);
    {
        let world = app.world_mut().unwrap();
        world
            .get_mut::<ParticleEmitter2d>(entity)
            .unwrap()
            .set_rate(0.0)
            .unwrap();
        let mut state = world.get_mut::<ParticleEmitterState2d>(entity).unwrap();
        state.emit(usize::MAX);
        state.emit(usize::MAX);
    }

    app.step_fixed(tick).unwrap();
    assert_eq!(instances(&app, entity).len(), 3);
    assert!(instances(&app, entity).all(|particle| particle.color.a == 0.5));
    app.step_fixed(tick).unwrap();
    assert_eq!(instances(&app, entity).len(), 0);

    {
        let world = app.world_mut().unwrap();
        let mut state = world.get_mut::<ParticleEmitterState2d>(entity).unwrap();
        state.emit(1);
        state.emit(2);
    }
    app.step_fixed(tick).unwrap();
    assert_eq!(instances(&app, entity).len(), 3);
    assert!(instances(&app, entity).all(|particle| particle.color.a == 1.0));
}

#[test]
fn rate_changes_preserve_fractional_fixed_step_credit() {
    let mut app = particle_app();
    let entity = spawn_emitter(
        &mut app,
        ParticleEmitterConfig {
            rate: 1.0,
            ..Default::default()
        },
    );
    let tick = Duration::from_millis(100);
    for _ in 0..4 {
        app.step_fixed(tick).unwrap();
    }
    assert_eq!(instances(&app, entity).len(), 0);

    app.world_mut()
        .unwrap()
        .get_mut::<ParticleEmitter2d>(entity)
        .unwrap()
        .set_rate(0.0)
        .unwrap();
    for _ in 0..8 {
        app.step_fixed(tick).unwrap();
    }
    assert_eq!(instances(&app, entity).len(), 0);

    {
        let world = app.world_mut().unwrap();
        let mut emitter = world.get_mut::<ParticleEmitter2d>(entity).unwrap();
        emitter.set_rate(2.0).unwrap();
        assert!(matches!(
            emitter.set_rate(f32::NAN),
            Err(ParticleEmitterError::InvalidRate)
        ));
        assert_eq!(emitter.rate(), 2.0);
    }
    for _ in 0..2 {
        app.step_fixed(tick).unwrap();
        assert_eq!(instances(&app, entity).len(), 0);
    }
    app.step_fixed(tick).unwrap();
    assert_eq!(instances(&app, entity).len(), 1);
}

#[test]
fn local_quads_follow_current_hierarchy_and_world_quads_keep_their_birth_transform() {
    let mut app = particle_app();
    let texture = allocate_anonymous_handle().unwrap();
    let config = ParticleEmitterConfig {
        max_particles: 2,
        burst: 1,
        lifetime_range: (1.0..=1.0).into(),
        speed_range: (2.0..=2.0).into(),
        angle_range: (0.0..=0.0).into(),
        gravity: Vec2::new(0.0, -4.0),
        size_over_life: [4.0, 2.0].into(),
        color_over_life: [
            Color::rgba(0.25, 0.5, 1.0, 1.0),
            Color::rgba(0.75, 1.5, 0.5, 0.0),
        ]
        .into(),
        alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Additive),
        layer: -2,
        sort_key: 6,
        ..Default::default()
    };
    let world = app.world_mut().unwrap();
    let parent = world
        .spawn(Transform {
            translation: Vec2::new(10.0, 20.0).extend(0.0),
            scale: Vec2::new(2.0, 3.0).extend(1.0),
            ..Default::default()
        })
        .id();
    let child_transform = Transform {
        translation: Vec2::new(1.0, 2.0).extend(0.0),
        ..Default::default()
    };
    let detached_space = world
        .spawn((
            ChildOf(parent),
            child_transform,
            ParticleEmitter2d::new(config.clone()).unwrap(),
        ))
        .id();
    let local_space = world
        .spawn((
            ChildOf(parent),
            child_transform,
            ParticleEmitter2d::new(ParticleEmitterConfig {
                local_space: true,
                ..config
            })
            .unwrap(),
        ))
        .id();
    for entity in [detached_space, local_space] {
        world
            .get_mut::<ParticleEmitterState2d>(entity)
            .unwrap()
            .set_texture(Some(texture));
    }
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |time: Res<FixedTime>, mut transforms: Query<&mut Transform>| {
            if time.tick() == 2 {
                *transforms.get_mut(parent).unwrap() = Transform {
                    translation: Vec2::new(80.0, 40.0).extend(0.0),
                    rotation: nara_core::Quat::from_rotation_z(FRAC_PI_2),
                    scale: Vec2::new(4.0, 2.0).extend(1.0),
                };
            }
        })
        .in_set(FixedUpdateSet::Simulate),
    )
    .unwrap();

    let tick = Duration::from_millis(500);
    app.step_fixed(tick).unwrap();
    for entity in [detached_space, local_space] {
        let born = instances(&app, entity).next().unwrap();
        assert_eq!(born.world_center, Vec2::new(12.0, 26.0));
        app.world_mut()
            .unwrap()
            .get_mut::<ParticleEmitterState2d>(entity)
            .unwrap()
            .emit(1);
    }

    app.step_fixed(tick).unwrap();
    let world = instances(&app, detached_space).collect::<Vec<_>>();
    let local = instances(&app, local_space).collect::<Vec<_>>();
    assert_eq!(world.len(), 2);
    assert_eq!(local.len(), 2);
    assert_eq!(world[0].world_center, Vec2::new(14.0, 25.5));
    assert_eq!(world[0].world_x_axis, Vec2::new(3.0, 0.0));
    assert_eq!(world[0].world_y_axis, Vec2::new(0.0, 4.5));
    let anchor = world[0].parallax_anchor().unwrap();
    assert_eq!(
        anchor.place(world[0].world_center, Vec2::splat(20.0)),
        world[0].world_center
    );
    assert_eq!(local[0].parallax_anchor(), None);
    assert!(
        local[0]
            .world_center
            .abs_diff_eq(Vec2::new(77.0, 48.0), 1e-5)
    );
    assert!(local[0].world_x_axis.abs_diff_eq(Vec2::new(0.0, 6.0), 1e-5));
    assert!(
        local[0]
            .world_y_axis
            .abs_diff_eq(Vec2::new(-3.0, 0.0), 1e-5)
    );

    for particle in [world[0], local[0]] {
        assert_eq!(particle.color, Color::rgba(0.5, 1.0, 0.75, 0.5));
        assert_eq!(particle.texture, Some(texture));
        assert_eq!(
            particle.alpha_mode,
            AlphaMode::Blend(nara_asset::BlendMode::Additive)
        );
        assert_eq!((particle.layer, particle.sort_key), (-2, 6));
    }
    for particle in [world[1], local[1]] {
        assert!(
            particle
                .world_center
                .abs_diff_eq(Vec2::new(76.0, 44.0), 1e-5)
        );
    }
}

#[test]
fn world_particle_birth_anchors_keep_nested_camera_response_after_the_parent_moves() {
    for clock in [ParticleClock2d::Fixed, ParticleClock2d::Virtual] {
        let mut app = particle_app();
        let world = app.world_mut().unwrap();
        let parent_pose =
            Transform::from_xy(10.0, 20.0).with_scale(Vec2::new(2.0, -3.0).extend(1.0));
        let parent = world.spawn(parent_pose).id();
        let outer_layer = ParallaxLayer2d {
            offset: Vec2::new(3.0, -2.0),
            factor: Vec2::new(0.5, 0.25),
        };
        let outer = world
            .spawn((
                ChildOf(parent),
                outer_layer,
                Transform::from_xy(100.0, 200.0),
            ))
            .id();
        let pass_through = world.spawn(ChildOf(outer)).id();
        let inner_layer = ParallaxLayer2d {
            offset: Vec2::new(-1.0, 1.0),
            factor: Vec2::new(-0.25, 0.5),
        };
        let inner = world.spawn((ChildOf(pass_through), inner_layer)).id();
        let local_pose = Transform::from_xy(1.0, 2.0);
        let [world_emitter, local_emitter] = [false, true].map(|local_space| {
            world
                .spawn((
                    ChildOf(inner),
                    local_pose,
                    ParticleEmitter2d::new(ParticleEmitterConfig {
                        burst: 1,
                        clock,
                        local_space,
                        ..Default::default()
                    })
                    .unwrap(),
                ))
                .id()
        });
        let advance = |app: &mut App| {
            let delta = Duration::from_millis(16);
            match clock {
                ParticleClock2d::Fixed => app.step_fixed(delta),
                ParticleClock2d::Virtual => app.update_with_delta(delta),
            }
            .unwrap();
        };
        advance(&mut app);
        let born = instances(&app, world_emitter).next().unwrap();
        let local_born = instances(&app, local_emitter).next().unwrap();

        let moved_pose = Transform {
            translation: Vec2::new(50.0, -10.0).extend(0.0),
            ..parent_pose
        };
        let world = app.world_mut().unwrap();
        world.entity_mut(parent).insert(moved_pose);
        world.entity_mut(inner).remove::<ParallaxLayer2d>();
        world
            .get_mut::<ParticleEmitterState2d>(world_emitter)
            .unwrap()
            .burst(1);
        advance(&mut app);

        let mut particles = instances(&app, world_emitter);
        let old = particles.next().unwrap();
        let new = particles.next().unwrap();
        let local = instances(&app, local_emitter).next().unwrap();
        assert_eq!(old.world_center, born.world_center);
        assert_eq!(old.parallax_anchor(), born.parallax_anchor());
        assert_eq!(local.parallax_anchor(), None);
        assert_eq!(local.world_center, new.world_center);
        assert_ne!(local.world_center, local_born.world_center);

        let birth_origin = projected(parent_pose)
            .transform_point2(outer_layer.offset + inner_layer.offset + local_pose.xy());
        let moved_origin =
            projected(moved_pose).transform_point2(outer_layer.offset + local_pose.xy());
        for center in [Vec2::new(12.0, -8.0), Vec2::new(-4.0, 8.0)] {
            assert_eq!(
                old.parallax_anchor()
                    .unwrap()
                    .place(old.world_center, center),
                birth_origin + center * (outer_layer.factor + inner_layer.factor)
            );
            assert_eq!(
                new.parallax_anchor()
                    .unwrap()
                    .place(new.world_center, center),
                moved_origin + center * outer_layer.factor
            );
        }
    }
}

#[test]
fn despawning_the_hierarchy_removes_the_live_pool() {
    let mut app = particle_app();
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::IDENTITY).id();
    let child = world
        .spawn((
            ChildOf(parent),
            ParticleEmitter2d::new(ParticleEmitterConfig {
                burst: 1,
                ..Default::default()
            })
            .unwrap(),
        ))
        .id();
    let tick = Duration::from_millis(16);
    app.step_fixed(tick).unwrap();
    assert_eq!(instances(&app, child).len(), 1);

    assert!(app.world_mut().unwrap().despawn(parent));
    app.step_fixed(tick).unwrap();
    let world = app.world_mut().unwrap();
    assert!(world.get_entity(child).is_err());
    assert_eq!(world.query::<&ParticleEmitter2d>().iter(world).count(), 0);
}

#[test]
fn construction_rejects_invalid_settings_and_impossible_capacity() {
    let config = ParticleEmitterConfig::default();
    assert!(matches!(
        ParticleEmitter2d::new(ParticleEmitterConfig {
            max_particles: 0,
            ..config.clone()
        }),
        Err(ParticleEmitterError::ZeroCapacity)
    ));
    assert!(matches!(
        ParticleEmitter2d::new(ParticleEmitterConfig {
            lifetime_range: (0.0..=1.0).into(),
            ..config.clone()
        }),
        Err(ParticleEmitterError::InvalidLifetimeRange)
    ));
    assert!(matches!(
        ParticleEmitter2d::new(ParticleEmitterConfig {
            max_particles: u32::MAX,
            ..config
        }),
        Err(ParticleEmitterError::CapacityLimit)
    ));
}

#[test]
fn runtime_controls_freeze_live_particles_and_apply_settings_transactionally() {
    let mut app = particle_app();
    let entity = spawn_emitter(
        &mut app,
        ParticleEmitterConfig {
            max_particles: 4,
            burst: 2,
            lifetime_range: (4.0..=4.0).into(),
            ..Default::default()
        },
    );
    let tick = Duration::from_millis(250);
    app.step_fixed(tick).unwrap();
    let texture = allocate_anonymous_handle().unwrap();
    let region = TextureRegion::new(Vec2::splat(0.5), Vec2::splat(0.25));
    let tint = Color::rgb(0.8, 0.4, 0.2);
    {
        let world = app.world_mut().unwrap();
        let (mut emitter, mut state) = world
            .query::<(&mut ParticleEmitter2d, &mut ParticleEmitterState2d)>()
            .get_mut(world, entity)
            .unwrap();
        assert_eq!(emitter.config().max_particles, 4);
        assert_eq!(state.particle_count(), 2);
        state.pause();
        assert!(state.is_paused());
        state.burst(usize::MAX);
        emitter.set_gravity(Vec2::new(0.0, -8.0)).unwrap();
        emitter.set_color_over_life([tint; 2]).unwrap();
        emitter.set_size_over_life([2.0; 2]).unwrap();
        state.set_texture(Some(texture));
        emitter.set_texture_region(Some(region)).unwrap();
        emitter.set_layer(5);
        emitter.set_sort_key(-2);
        emitter.set_alpha_mode(AlphaMode::Blend(nara_asset::BlendMode::Additive));

        let prior = emitter.config().clone();
        assert!(matches!(
            state.apply_config(
                &mut emitter,
                ParticleEmitterConfig {
                    max_particles: u32::MAX,
                    ..prior.clone()
                }
            ),
            Err(ParticleEmitterError::CapacityLimit)
        ));
        assert!(matches!(
            state.apply_config(
                &mut emitter,
                ParticleEmitterConfig {
                    size_stops: Some(vec![(0.5, 2.0).into(), (0.5, 4.0).into()]),
                    ..prior.clone()
                }
            ),
            Err(ParticleEmitterError::InvalidCurveStops)
        ));
        assert!(emitter.set_gravity(Vec2::splat(f32::NAN)).is_err());
        assert!(emitter.set_size_over_life([0.0, -1.0]).is_err());
        assert!(
            emitter
                .set_color_over_life([Color::WHITE.with_alpha(1.1); 2])
                .is_err()
        );
        assert!(
            emitter
                .set_texture_region(Some(TextureRegion::new(Vec2::ONE, Vec2::ONE)))
                .is_err()
        );
        assert_eq!(*emitter.config(), prior);
    }
    app.step_fixed(tick).unwrap();
    let frozen = instances(&app, entity).collect::<Vec<_>>();
    assert_eq!(frozen.len(), 2);
    for instance in frozen {
        assert_eq!(instance.world_center, Vec2::ZERO);
        assert_eq!((instance.world_x_axis, instance.color), (Vec2::X, tint));
        assert_eq!(
            (instance.texture, instance.texture_region),
            (Some(texture), Some(region))
        );
        assert_eq!(
            (instance.layer, instance.sort_key, instance.alpha_mode),
            (5, -2, AlphaMode::Blend(nara_asset::BlendMode::Additive))
        );
    }
    app.world_mut()
        .unwrap()
        .get_mut::<ParticleEmitterState2d>(entity)
        .unwrap()
        .resume();
    app.step_fixed(tick).unwrap();
    let resumed = instances(&app, entity).collect::<Vec<_>>();
    assert_eq!(resumed.len(), 4);
    assert_eq!(resumed[0].world_center, Vec2::new(0.0, -0.25));
    assert_eq!(resumed[3].world_center, Vec2::ZERO);

    {
        let world = app.world_mut().unwrap();
        let (mut emitter, mut state) = world
            .query::<(&mut ParticleEmitter2d, &mut ParticleEmitterState2d)>()
            .get_mut(world, entity)
            .unwrap();
        let config = ParticleEmitterConfig {
            max_particles: 3,
            burst: 10,
            ..emitter.config().clone()
        };
        state.apply_config(&mut emitter, config).unwrap();
        assert_eq!(
            (state.particle_count(), emitter.config().max_particles),
            (3, 3)
        );
        state.burst(2);
        state.clear();
        assert_eq!(state.particle_count(), 0);
    }
    app.step_fixed(tick).unwrap();
    assert_eq!(instances(&app, entity).len(), 0);
}

#[test]
fn emission_shapes_use_local_coordinates_and_seeded_uniform_samples() {
    let mut app = particle_app();
    let shapes = [
        EmissionShape2d::Point,
        EmissionShape2d::Circle {
            radius: 4.0,
            edge_only: true,
        },
        EmissionShape2d::Circle {
            radius: 4.0,
            edge_only: false,
        },
        EmissionShape2d::Box {
            half_extents: Vec2::new(3.0, 1.0),
        },
    ];
    let transform = Transform::from_xy(7.0, -11.0)
        .with_scale(Vec2::new(-2.0, 0.5).extend(1.0))
        .with_rotation_z(FRAC_PI_2);
    let entities = shapes.map(|shape| {
        let entity = spawn_emitter(
            &mut app,
            ParticleEmitterConfig {
                burst: 128,
                shape,
                seed: 141,
                ..Default::default()
            },
        );
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .insert(transform);
        entity
    });
    app.step_fixed(Duration::from_millis(10)).unwrap();
    let positions = entities.map(|entity| {
        instances(&app, entity)
            .map(|particle| {
                projected(transform)
                    .inverse()
                    .transform_point2(particle.world_center)
            })
            .collect::<Vec<_>>()
    });
    assert!(positions[0].iter().all(|p| p.length() < 1e-5));
    assert!(positions[1].iter().all(|p| (p.length() - 4.0).abs() < 1e-5));
    assert!(positions[2].iter().all(|p| p.length() <= 4.00001));
    let mean_radius_squared = positions[2].iter().map(|p| p.length_squared()).sum::<f32>() / 128.0;
    assert!((6.0..10.0).contains(&mean_radius_squared));
    assert!(
        positions[3]
            .iter()
            .all(|p| p.abs().cmple(Vec2::new(3.00001, 1.00001)).all())
    );
    assert!(positions[3].iter().any(|p| p.x > 2.0 && p.y < -0.5));
}

#[test]
fn rotation_and_curves_follow_age_and_clamp_to_the_nearest_stop() {
    let mut app = particle_app();
    let red = Color::rgb(1.0, 0.0, 0.0);
    let green = Color::rgb(0.0, 1.0, 0.0);
    let entity = spawn_emitter(
        &mut app,
        ParticleEmitterConfig {
            burst: 1,
            lifetime_range: (1.0..=1.0).into(),
            initial_rotation_range: (FRAC_PI_2..=FRAC_PI_2).into(),
            angular_velocity_range: (std::f32::consts::PI..=std::f32::consts::PI).into(),
            size_stops: Some(vec![
                (0.25, 2.0).into(),
                (0.5, 6.0).into(),
                (0.75, 4.0).into(),
            ]),
            color_stops: Some(vec![
                (0.25, red).into(),
                (0.5, green).into(),
                (0.75, Color::TRANSPARENT).into(),
            ]),
            ..Default::default()
        },
    );
    app.step_fixed(Duration::from_millis(10)).unwrap();
    let born = instances(&app, entity).next().unwrap();
    assert_eq!(born.color, red);
    assert!(born.world_x_axis.abs_diff_eq(Vec2::Y, 1e-5));
    app.step_fixed(Duration::from_millis(375)).unwrap();
    let midway = instances(&app, entity).next().unwrap();
    assert_eq!(midway.color, red.lerp(green, 0.5));
    assert!(midway.world_x_axis.abs_diff_eq(
        Vec2::from_angle(7.0 * std::f32::consts::PI / 8.0) * 2.0,
        1e-5
    ));
    app.step_fixed(Duration::from_millis(500)).unwrap();
    let tail = instances(&app, entity).next().unwrap();
    assert_eq!(tail.color, Color::TRANSPARENT);
    assert!((tail.world_y_axis.length() - 2.0).abs() < 1e-5);
}

#[test]
fn virtual_emitters_advance_between_fixed_ticks_and_respect_clock_pause() {
    let mut app = particle_app();
    let config = ParticleEmitterConfig {
        burst: 1,
        lifetime_range: (1.0..=1.0).into(),
        speed_range: (10.0..=10.0).into(),
        angle_range: (0.0..=0.0).into(),
        ..Default::default()
    };
    let virtual_emitter = spawn_emitter(
        &mut app,
        ParticleEmitterConfig {
            clock: ParticleClock2d::Virtual,
            ..config.clone()
        },
    );
    let fixed_emitter = spawn_emitter(&mut app, config);
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert_eq!(instances(&app, fixed_emitter).len(), 1);
    assert_eq!(instances(&app, virtual_emitter).len(), 0);
    for _ in 0..2 {
        app.update_with_delta(Duration::from_millis(5)).unwrap();
    }
    let virtual_particle = instances(&app, virtual_emitter).next().unwrap();
    assert!(
        virtual_particle
            .world_center
            .abs_diff_eq(Vec2::new(0.05, 0.0), 1e-6)
    );
    assert_eq!(
        instances(&app, fixed_emitter).next().unwrap().world_center,
        Vec2::ZERO
    );
    let settings = app
        .world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .into_inner();
    settings.set_paused(true);
    app.update_with_delta(Duration::from_millis(200)).unwrap();
    assert_eq!(
        instances(&app, virtual_emitter).next(),
        Some(virtual_particle)
    );
}

fn projected(pose: Transform) -> nara_core::Affine2 {
    let (origin, x_axis, y_axis, _) = GlobalTransform::from(pose).affine_2d_axes();
    nara_core::Affine2::from_cols(x_axis, y_axis, origin)
}
