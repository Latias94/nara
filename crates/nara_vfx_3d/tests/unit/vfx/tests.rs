use std::{f32::consts::FRAC_PI_2, sync::Arc, time::Duration};

use nara_asset::model::{MeshAsset, MeshAttributes};
use nara_core::{Affine3A, Quat, Vec3};
use nara_ecs::World;
use nara_render_data::RenderLayers;
use nara_scene::spatial::{SpatialPlugin, Visibility};

use super::*;
use crate::vfx::scene::VfxGeometry;

impl VfxScene {
    fn capture(&mut self, world: &World, layers: RenderLayers) {
        self.capture_with_queries(world, layers, &mut VfxQueries::default());
    }
}

fn emitter() -> ParticleEmitter3d {
    ParticleEmitter3d::new(ParticleSettings3d {
        rate: 0.0,
        lifetime: 2.0,
        velocity: Vec3::X,
        velocity_spread: Vec3::ZERO,
        ..Default::default()
    })
}

fn relative_position(position: [f64; 3], origin: Vec3) -> Vec3 {
    Vec3::from_array(std::array::from_fn(|axis| {
        (position[axis] - f64::from(origin[axis])) as f32
    }))
}

#[test]
fn deferred_texture_recovers_for_live_particles_and_trails_without_resetting_them() {
    use nara_asset::{
        AssetAppExt, AssetLoadError, AssetPlugin, AssetProductRef, AssetServer, AssetStates,
        LoadState, NpakEntryKind, RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetSource,
        image::{ImageColorSpace, ImageExtent, ImageFormat},
    };
    use nara_core::AssetId;
    use nara_scene::components::{ParticleEmitter3dSource, Trail3dSource};
    use std::{
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        time::Instant,
    };

    #[derive(Clone)]
    struct ColdImage(Arc<StagedImage>);

    struct StagedImage {
        ready: AtomicBool,
        reads: AtomicUsize,
        bytes: Vec<u8>,
    }

    impl RuntimeAssetBackend for ColdImage {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Cooked
        }

        fn read_asset(
            &self,
            id: AssetId,
            _: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            self.0.reads.fetch_add(1, Ordering::Relaxed);
            self.probe_resident(AssetProductRef::primary(id), None)?;
            Ok(self.0.bytes.clone())
        }

        fn probe_resident(
            &self,
            reference: AssetProductRef,
            _: Option<NpakEntryKind>,
        ) -> Result<(), AssetLoadError> {
            self.0
                .ready
                .load(Ordering::Relaxed)
                .then_some(())
                .ok_or(AssetLoadError::NotResident { reference })
        }
    }

    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        nara_asset::image::ImagePlugin,
        SpatialPlugin,
        crate::Vfx3dSimulationPlugin,
    ))
    .unwrap();
    let pixels = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![0, 255, 0, 255],
    )
    .unwrap();
    let backend = Arc::new(StagedImage {
        ready: AtomicBool::new(false),
        reads: AtomicUsize::new(0),
        bytes: pixels.encode_cooked().unwrap(),
    });
    app.set_asset_source(RuntimeAssetSource::new(ColdImage(backend.clone())))
        .unwrap();
    let texture = AssetProductRef::primary("ed887534-027e-4735-a0ff-871c4aeefab2".parse().unwrap());
    let world = app.world_mut().unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<ImageAsset>(texture)
        .unwrap();
    let effect = world
        .spawn((
            ParticleEmitter3dSource {
                texture: Some(texture),
                rate: 0.0,
                ..Default::default()
            },
            Trail3dSource {
                texture: Some(texture),
                ..Default::default()
            },
        ))
        .id();
    world.spawn(Billboard3d::default().with_image(handle));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !app
        .world()
        .resource::<AssetStates>()
        .state(handle.id())
        .is_some_and(|state| state.load_state() == &LoadState::NotResident { reference: texture })
    {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(Instant::now() < deadline, "the texture load must defer");
        std::thread::yield_now();
    }

    let world = app.world_mut().unwrap();
    let mut emitter = world.get_mut::<ParticleEmitter3d>(effect).unwrap();
    emitter.burst(3);
    emitter.advance(Affine3A::IDENTITY, 0.0);
    let mut trail = world.get_mut::<Trail3d>(effect).unwrap();
    trail.advance(Vec3::ZERO, 0.0);
    trail.advance(Vec3::X, 0.0);
    assert_eq!(trail.point_count(), 2);
    *world.get_mut::<Transform>(effect).unwrap() = Transform::from_translation(Vec3::X);
    let mut scene = VfxScene::default();
    scene.capture(world, RenderLayers::DEFAULT);
    assert!(scene.styles.len() >= 3 && scene.styles.iter().all(|style| style.image.is_none()));
    assert_eq!(backend.reads.load(Ordering::Relaxed), 1);

    backend.ready.store(true, Ordering::Relaxed);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO).unwrap();
        scene.capture(app.world(), RenderLayers::DEFAULT);
        if scene.styles.len() >= 3
            && scene
                .styles
                .iter()
                .all(|style| style.image.as_ref() == Some(&pixels))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the live VFX must capture the published texture"
        );
        std::thread::yield_now();
    }
    let world = app.world();
    assert_eq!(
        world
            .get::<ParticleEmitter3d>(effect)
            .unwrap()
            .particle_count(),
        3
    );
    assert_eq!(world.get::<Trail3d>(effect).unwrap().point_count(), 2);
    assert_eq!(backend.reads.load(Ordering::Relaxed), 2);
}

#[test]
fn bursts_limit_live_particles_and_retire_expired_state() {
    let mut emitter = emitter();
    emitter.settings.max_particles = 2;
    emitter.burst(usize::MAX);
    emitter.advance(Affine3A::IDENTITY, 0.0);
    assert_eq!(emitter.live_count(), 2);
    emitter.advance(Affine3A::IDENTITY, 2.0);
    assert_eq!(emitter.live_count(), 0);
}

#[test]
fn pause_freezes_simulation_and_clear_discards_pending_emission() {
    let mut emitter = emitter();
    emitter.burst(1);
    emitter.advance(Affine3A::IDENTITY, 0.0);

    emitter.pause();
    assert!(emitter.is_paused());
    emitter.burst(2);
    let moved = Affine3A::from_translation(10.0 * Vec3::X);
    emitter.advance(moved, 3.0);
    assert_eq!(emitter.particle_count(), 1);
    assert_eq!(emitter.particles()[0].position, [0.0; 3]);
    assert_eq!(emitter.particles()[0].normalized_age(), 0.0);

    emitter.resume();
    assert!(!emitter.is_paused());
    emitter.advance(moved, 0.25);
    assert_eq!(emitter.particle_count(), 3);
    assert_eq!(emitter.particles()[0].position, [0.25, 0.0, 0.0]);
    assert_eq!(emitter.particles()[1].position, [10.0, 0.0, 0.0]);

    emitter.settings.rate = 4.0;
    emitter.advance(moved, 0.125);
    emitter.burst(32);
    emitter.pause();
    emitter.clear();
    assert!(emitter.is_paused());
    assert_eq!(emitter.particle_count(), 0);
    emitter.resume();
    emitter.advance(moved, 0.125);
    assert_eq!(emitter.particle_count(), 0);
}

#[test]
fn emission_shapes_sample_deterministic_positions_and_cone_directions() {
    let sample = |shape| {
        let mut emitter = emitter();
        emitter.settings.velocity = Vec3::Y;
        emitter.emission_shape = shape;
        emitter.burst(32);
        emitter.advance(Affine3A::IDENTITY, 0.0);
        assert_eq!(emitter.particle_count(), 32);
        emitter
            .particles()
            .iter()
            .map(|particle| {
                (
                    relative_position(particle.position, Vec3::ZERO),
                    particle.velocity,
                )
            })
            .collect::<Vec<_>>()
    };
    assert!(
        sample(EmissionShape3d::Point)
            .iter()
            .all(|&(position, velocity)| { position == Vec3::ZERO && velocity == Vec3::Y })
    );

    let sphere = |surface_only| EmissionShape3d::Sphere {
        radius: 2.0,
        surface_only,
    };
    for (position, _) in sample(sphere(true)) {
        assert!((position.length() - 2.0).abs() < 1e-5);
    }
    let volume = sample(sphere(false));
    assert!(volume.iter().all(|(position, _)| position.length() <= 2.0));
    assert!(volume.iter().any(|(position, _)| position.length() < 1.5));
    assert_eq!(volume, sample(sphere(false)));

    let half_extents = Vec3::new(1.0, 2.0, 0.0);
    for (position, _) in sample(EmissionShape3d::Box { half_extents }) {
        assert!(position.abs().cmple(half_extents).all());
        assert_ne!(position, Vec3::ZERO);
    }

    let angle = 0.5;
    for (position, velocity) in sample(EmissionShape3d::Cone { angle, radius: 2.0 }) {
        assert_eq!(position.y, 0.0);
        assert!(position.length() <= 2.0);
        let (sin, cos) = (angle * position.length() * 0.5).sin_cos();
        let direction = Vec3::Y * cos + position.normalize_or_zero() * sin;
        assert!(velocity.abs_diff_eq(direction, 1e-5));
    }
}

#[test]
fn continuous_births_follow_emitter_path_and_keep_fractional_credit() {
    let mut emitter = emitter();
    emitter.settings.rate = 4.0;
    emitter.settings.velocity = Vec3::ZERO;
    emitter.advance(Affine3A::IDENTITY, 0.125);
    assert_eq!(emitter.live_count(), 0);
    emitter.advance(Affine3A::from_translation(Vec3::X * 3.0), 0.375);
    let [older, newer] = emitter.particles() else {
        panic!("expected both continuous births");
    };
    assert!((older.position[0] - 1.0).abs() < 1e-6);
    assert_eq!(newer.position, [3.0, 0.0, 0.0]);
    assert_eq!(older.normalized_age(), 0.125);
    assert_eq!(newer.normalized_age(), 0.0);
}

#[test]
fn world_particles_keep_small_birth_offsets_and_motion_after_a_far_rebase() {
    let simulate = |base: Vec3| {
        let mut emitter = emitter();
        emitter.emission_shape = EmissionShape3d::Box {
            half_extents: Vec3::splat(0.0625),
        };
        emitter.settings.rate = 4.0;
        emitter.settings.velocity = Vec3::X * 0.0625;
        let moved = Affine3A::from_translation(base + Vec3::X);
        emitter.advance(Affine3A::from_translation(base), 0.125);
        emitter.advance(moved, 0.375);
        assert_eq!(emitter.live_count(), 2);
        emitter.settings.rate = 0.0;
        for _ in 0..8 {
            emitter.advance(moved, 0.125);
        }
        emitter.translate_origin((-base).as_dvec3().to_array());
        emitter
    };

    let near = simulate(Vec3::ZERO);
    let far = simulate(Vec3::X * 4_194_304.0);
    for (near, far) in near.particles().iter().zip(far.particles()) {
        assert!((near.position[0] - far.position[0]).abs() < 1e-7);
        assert_eq!(near.position[1], far.position[1]);
        assert_eq!(near.position[2], far.position[2]);
        assert_eq!(near.normalized_age(), far.normalized_age());
    }
}

#[test]
fn origin_barrier_moves_disabled_world_effects_by_their_published_displacement() {
    use nara_app::FixedTime;
    use nara_ecs::{ChildOf, Disabled};
    use nara_scene::{FloatingOrigin3d, WorldOriginOffset3d, spatial::OriginExempt};

    #[derive(Component)]
    struct CustomDisabled;

    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    install(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<CustomDisabled>();
    let delta = Vec3::X * 16_777_216.0;
    let start = delta + Vec3::X * 4.0;
    let root = world
        .spawn((FloatingOrigin3d, Transform::from_translation(delta)))
        .id();
    let exempt_root = world.spawn(OriginExempt).id();
    let mut effects = Vec::new();
    for (parent, local, expected, with_builtin_disabler) in [
        (root, Vec3::X * 3.0, Vec3::X * 3.0, false),
        (root, Vec3::X * 3.0, Vec3::X * 3.0, true),
        (exempt_root, start, start, true),
    ] {
        let mut emitter = emitter();
        emitter.burst(1);
        emitter.advance(Affine3A::from_translation(start), 0.0);
        emitter.local_space = true;
        emitter.burst(1);
        emitter.advance(Affine3A::from_translation(start), 0.0);
        let mut trail = Trail3d::default();
        trail.advance(start, 0.0);
        trail.advance(start + Vec3::X * 2.0, 0.0);
        let mut effect = world.spawn((
            emitter,
            trail,
            Transform::from_translation(local),
            GlobalTransform::from_transform(Transform::from_translation(start)),
            ChildOf(parent),
            CustomDisabled,
        ));
        if with_builtin_disabler {
            effect.insert(Disabled);
        }
        effects.push((effect.id(), expected));
    }
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(world.resource::<WorldOriginOffset3d>().last_delta, delta);

    for (entity, expected) in effects {
        let mut emitter = world.get_mut::<ParticleEmitter3d>(entity).unwrap();
        let [world_particle, local_particle] = emitter.particles() else {
            panic!("expected one particle in each simulation space");
        };
        assert_eq!(world_particle.position[0], f64::from(expected.x));
        assert_eq!(local_particle.position[0], 0.0);
        emitter.local_space = false;
        emitter.settings.rate = 4.0;
        emitter.advance(Affine3A::from_translation(expected), 0.375);
        assert_eq!(
            emitter.particles()[2].position[0],
            f64::from(expected.x) + 0.125
        );

        let trail = world.get::<Trail3d>(entity).unwrap();
        assert_eq!(trail.points()[0].position, expected);
        assert_eq!(trail.points()[1].position, expected + Vec3::X * 2.0);
    }
}

#[test]
fn world_gravity_and_drag_integrate_across_frame_sizes() {
    let simulate = |steps: u32, drag| {
        let mut emitter = emitter();
        emitter.settings.drag = drag;
        emitter.settings.gravity = Vec3::NEG_Y * 4.0;
        emitter.burst(1);
        let transform = Affine3A::from_quat(Quat::from_rotation_z(std::f32::consts::FRAC_PI_2));
        emitter.advance(transform, 0.0);
        for _ in 0..steps {
            emitter.advance(Affine3A::IDENTITY, 1.0 / f64::from(steps));
        }
        (
            relative_position(emitter.particles()[0].position, Vec3::ZERO),
            emitter.particles()[0].velocity,
        )
    };
    for drag in [0.0, 1e-6, 2.0] {
        let (position, velocity) = simulate(1, drag);
        let (small_position, small_velocity) = simulate(20, drag);
        assert!(position.abs_diff_eq(small_position, 1e-5));
        assert!(velocity.abs_diff_eq(small_velocity, 1e-5));
        if drag == 0.0 {
            assert!(position.abs_diff_eq(-Vec3::Y, 1e-5));
            assert!(velocity.abs_diff_eq(-3.0 * Vec3::Y, 1e-5));
        } else if drag == 2.0 {
            let travel = (1.0 - (-2.0_f32).exp()) * 0.5;
            assert!((position.y - (3.0 * travel - 2.0)).abs() < 1e-5);
            assert!((velocity.y - (3.0 * (-2.0_f32).exp() - 2.0)).abs() < 1e-5);
        }
    }
}

#[test]
fn lifetime_curves_validate_keys_and_sample_in_linear_space() {
    let size = LifetimeCurve::new(&[(0.25, 0.0_f32), (0.5, 1.0), (0.75, 0.0)]).unwrap();
    assert_eq!(size.sample(0.0), 0.0);
    assert_eq!(size.sample(0.375), 0.5);
    assert_eq!(size.sample(0.5), 1.0);
    assert_eq!(size.sample(1.0), 0.0);
    assert_eq!(
        LifetimeCurve::linear(Color::BLACK, Color::TRANSPARENT)
            .sample(0.25)
            .a,
        0.75
    );
    for keys in [[(0.5, 1.0), (0.5, 2.0)], [(0.0, 1.0), (f32::NAN, 2.0)]] {
        assert_eq!(
            LifetimeCurve::new(&keys),
            Err(LifetimeCurveError::KeyTime { index: 1 })
        );
    }
}

#[test]
fn trails_filter_near_samples_and_split_disconnected_strips() {
    let mut trail = Trail3d::new(TrailSettings3d {
        max_points: 4,
        lifetime: 1.0,
        min_distance: 0.25,
        ..Default::default()
    });
    trail.advance(Vec3::ZERO, 0.0);
    trail.advance(Vec3::X * 0.1, 0.1);
    assert_eq!(trail.point_count(), 1);
    trail.advance(Vec3::X * 0.5, 0.1);
    trail.settings.emitting = false;
    trail.advance(Vec3::X, 0.1);
    trail.settings.emitting = true;
    trail.advance(Vec3::X * 3.0, 0.1);
    assert!(trail.points()[2].break_before);
    trail.advance(Vec3::X * 3.5, 0.1);

    let mut world = World::new();
    let entity = world.spawn(trail).id();
    let mut scene = VfxScene::default();
    scene.capture(&world, RenderLayers::DEFAULT);
    assert_eq!(scene.items.len(), 2);
    for (item, x) in scene.items.iter().zip([0.0, 3.0]) {
        assert!(matches!(&item.geometry, VfxGeometry::Ribbon { start, end }
            if start.center.x == x && end.center.x == x + 0.5));
    }
    let mut trail = world.get_mut::<Trail3d>(entity).unwrap();
    trail.settings.emitting = false;
    trail.advance(Vec3::X * 3.5, 1.0);
    scene.capture(&world, RenderLayers::DEFAULT);
    assert!(!scene.has_visible(&RenderLayers::ALL.into()));
}

#[test]
fn app_updates_matching_transforms_once_and_capture_preserves_visibility() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    install(&mut app).unwrap();
    let start = Vec3::new(2.0, 1.0, -3.0);
    let mut emitter = emitter();
    emitter.burst(1);
    let world = app.world_mut().unwrap();
    let entity = world
        .spawn((emitter, Transform::from_translation(start)))
        .id();
    world.spawn((Billboard3d::default(), Visibility::Hidden));
    app.update_with_delta(Duration::ZERO).unwrap();

    let mut scene = VfxScene::default();
    for _ in 0..2 {
        scene.capture(app.world(), RenderLayers::DEFAULT);
        assert_eq!(scene.items.len(), 1);
        assert!(
            matches!(&scene.items[0].geometry, VfxGeometry::Quad { center, .. }
                if *center == start.as_dvec3().to_array())
        );
    }
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    scene.capture(app.world(), RenderLayers::DEFAULT);
    assert!(
        matches!(&scene.items[0].geometry, VfxGeometry::Quad { center, .. }
        if relative_position(*center, start).abs_diff_eq(0.1 * Vec3::X, 1e-5))
    );
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<ParticleEmitter3d>();
    scene.capture(app.world(), RenderLayers::DEFAULT);
    assert!(!scene.has_visible(&RenderLayers::ALL.into()));
}

#[test]
fn local_particles_follow_the_emitter_and_world_particles_keep_their_birth_pose() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    install(&mut app).unwrap();
    let mut emitter = emitter();
    emitter.settings.shape = ParticleShape3d::Mesh(Arc::new(
        MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            vec![0, 1, 2],
            MeshAttributes::default(),
        )
        .unwrap(),
    ));
    emitter.burst(1);
    let base = Vec3::splat(4_194_304.0);
    let initial = Vec3::new(2.0, 1.0, -3.0);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            emitter,
            Transform::from_translation(base + initial)
                .with_rotation(Quat::from_rotation_z(FRAC_PI_2)),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world_mut().unwrap();
    let mut emitter = world.get_mut::<ParticleEmitter3d>(entity).unwrap();
    emitter.local_space = true;
    emitter.burst(1);
    app.update_with_delta(Duration::ZERO).unwrap();

    let moved = Vec3::new(-1.0, 2.0, -4.0);
    *app.world_mut()
        .unwrap()
        .get_mut::<Transform>(entity)
        .unwrap() = Transform::from_translation(base + moved)
        .with_rotation(Quat::from_rotation_y(FRAC_PI_2))
        .with_scale(Vec3::splat(2.0));
    app.update_with_delta(Duration::from_millis(100)).unwrap();

    let mut scene = VfxScene::default();
    scene.capture(app.world(), RenderLayers::DEFAULT);
    assert_eq!(scene.items.len(), 2);
    for (item, (position, axis)) in scene.items.iter().zip([
        (initial + Vec3::Y * 0.1, Vec3::Y),
        (moved + Vec3::NEG_Z * 0.2, Vec3::NEG_Z),
    ]) {
        assert!(matches!(
            &item.geometry,
            VfxGeometry::Mesh { center, orientation, .. }
                if relative_position(*center, base).abs_diff_eq(position, 1e-5)
                    && (*orientation * Vec3::X).abs_diff_eq(axis, 1e-5)
        ));
    }
}

#[test]
fn flipbook_frames_advance_left_to_right_then_top_to_bottom() {
    let mut emitter = emitter();
    emitter.flipbook = Some((2, 2));
    emitter.burst(1);
    emitter.advance(Affine3A::IDENTITY, 0.0);
    let mut world = World::new();
    let entity = world.spawn(emitter).id();
    let mut scene = VfxScene::default();
    for (u, v) in [(0.0, 0.0), (0.5, 0.0), (0.0, 0.5), (0.5, 0.5)] {
        scene.capture(&world, RenderLayers::DEFAULT);
        assert_eq!(scene.items[0].uv_rect, [u, v, 0.5, 0.5]);
        world
            .get_mut::<ParticleEmitter3d>(entity)
            .unwrap()
            .advance(Affine3A::IDENTITY, 0.5);
    }
    let mut emitter = world.get_mut::<ParticleEmitter3d>(entity).unwrap();
    emitter.flipbook = Some((0, 2));
    emitter.burst(1);
    emitter.advance(Affine3A::IDENTITY, 0.0);
    scene.capture(&world, RenderLayers::DEFAULT);
    assert_eq!(scene.items[0].uv_rect, FULL_UV_RECT);
}

#[test]
fn capture_admits_live_effects_only_on_active_layers() {
    let particles = RenderLayers::layer(3);
    let ribbons = RenderLayers::layer(5);
    let empty = RenderLayers::layer(7);
    let additive = VfxBlend3d(VfxBlendMode::Additive);
    let mut world = World::new();
    world.spawn(Billboard3d::default());
    world.spawn((Billboard3d::default(), RenderLayers::NONE));
    world.spawn((ParticleEmitter3d::default(), empty));
    let mut emitter = emitter();
    emitter.burst(1);
    emitter.advance(Affine3A::IDENTITY, 0.0);
    world.spawn((emitter, particles, additive));
    let mut ribbon = Trail3d::default();
    ribbon.advance(Vec3::ZERO, 0.0);
    ribbon.advance(Vec3::X, 0.1);
    world.spawn((ribbon, ribbons, additive));

    let mut scene = VfxScene::default();
    scene.capture(&world, particles.union(ribbons).union(empty));
    assert_eq!(scene.items.len(), 2);
    assert!(scene.has_visible(&particles.into()));
    assert!(scene.has_visible(&ribbons.into()));
    assert!(!scene.has_visible(&empty.union(RenderLayers::DEFAULT).into()));
    assert!(
        scene
            .styles
            .iter()
            .all(|style| style.blend == VfxBlendMode::Additive)
    );

    scene.capture(&world, RenderLayers::DEFAULT);
    assert_eq!(scene.items.len(), 1);
    assert_eq!(scene.styles[0].layers, RenderLayers::DEFAULT);
    assert_eq!(scene.styles[0].blend, VfxBlendMode::Alpha);

    scene.capture(&world, RenderLayers::NONE);
    assert!(!scene.has_visible(&RenderLayers::ALL.into()));
}

#[test]
fn world_vfx_samples_the_post_ik_socket_hierarchy_in_the_same_frame() {
    use nara_animation::{BoneSocket, BoneSocketTarget, LookAtIk3d, PosePostProcessPlugin};
    use nara_scene::spatial::{ChildOf, SpatialPlugin};

    let mut app = App::new();
    app.add_plugins((
        nara_asset::AssetPlugin,
        SpatialPlugin,
        crate::Vfx3dSimulationPlugin,
        PosePostProcessPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let bone = world.spawn(LookAtIk3d::new(Vec3::X)).id();
    let socket = world
        .spawn(BoneSocket {
            local_offset: Transform::from_translation(Vec3::NEG_Z),
            ..BoneSocket::new(BoneSocketTarget::Entity(bone.into()))
        })
        .id();
    let mut particles = emitter();
    particles.settings.velocity = Vec3::ZERO;
    let effect = world
        .spawn((
            ChildOf(socket),
            Transform::from_translation(Vec3::NEG_Z),
            particles,
            Trail3d::default(),
        ))
        .id();
    for direction in [Vec3::X, Vec3::NEG_X] {
        let world = app.world_mut().unwrap();
        world.get_mut::<LookAtIk3d>(bone).unwrap().target = direction;
        world.get_mut::<ParticleEmitter3d>(effect).unwrap().burst(1);
        app.update_with_delta(Duration::from_millis(100)).unwrap();
        let world = app.world();
        let expected = 2.0 * direction;
        let particle = world
            .get::<ParticleEmitter3d>(effect)
            .unwrap()
            .particles()
            .last()
            .unwrap()
            .position;
        assert!(relative_position(particle, Vec3::ZERO).abs_diff_eq(expected, 1e-5));
        let point = world
            .get::<Trail3d>(effect)
            .unwrap()
            .points()
            .back()
            .unwrap()
            .position;
        assert!(point.abs_diff_eq(expected, 1e-5));
    }
}

#[test]
fn authored_decal_hydrates_projector_and_updates_coverage() {
    use nara_scene::components::Decal3dSource;

    let mut app = App::new();
    app.add_plugins((
        nara_asset::AssetPlugin,
        SpatialPlugin,
        crate::Vfx3dSimulationPlugin,
    ))
    .unwrap();
    let source = Decal3dSource {
        half_extents: Vec3::new(0.6, 0.4, 0.2),
        color: Color::rgba(1.0, 0.5, 0.25, 0.75),
        ellipse: false,
        feather: 0.125,
        order: -3,
        ..Default::default()
    };
    let id = app.world_mut().unwrap().spawn(source).id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let decal = app.world().get::<Decal3d>(id).unwrap();
    assert_eq!(decal.order, source.order);
    assert_eq!(decal.half_extents, source.half_extents);
    assert_eq!(decal.color, source.color);
    assert_eq!(
        decal.coverage,
        DecalCoverage3d::Box {
            feather: source.feather
        }
    );
    app.world_mut()
        .unwrap()
        .get_mut::<Decal3dSource>(id)
        .unwrap()
        .ellipse = true;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().get::<Decal3d>(id).unwrap().coverage,
        DecalCoverage3d::Ellipse {
            feather: source.feather
        }
    );
}

fn publish_fixture<T: nara_asset::Asset>(
    world: &mut World,
    handle: nara_asset::Handle<T>,
    value: T,
) {
    let mut states = world.remove_resource::<nara_asset::AssetStates>().unwrap();
    world
        .resource_mut::<nara_asset::Assets<T>>()
        .commit_loaded(
            handle,
            value,
            &mut states,
            &mut nara_asset::AssetEvents::new(),
        )
        .unwrap();
    world.insert_resource(states);
}

#[test]
fn authored_effect_edits_keep_live_particles_and_points_and_reload_the_mesh() {
    use std::sync::Arc;

    use nara_asset::{AssetPlugin, AssetProductRef, AssetServer, AssetSnapshots};
    use nara_scene::components::{ParticleEmitter3dSource, Trail3dSource};

    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, crate::Vfx3dSimulationPlugin))
        .unwrap();
    let mesh = AssetProductRef::primary("0193f601-2100-7000-8000-000000000001".parse().unwrap());
    let world = app.world_mut().unwrap();
    let mesh_handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<MeshAsset>(mesh)
        .unwrap();
    publish_fixture(
        world,
        mesh_handle,
        MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            vec![0, 1, 2],
            MeshAttributes::default(),
        )
        .unwrap(),
    );
    let mut snapshots = AssetSnapshots::default();
    let root = world
        .spawn((
            ParticleEmitter3d::default(),
            ParticleEmitter3dSource {
                mesh: Some(mesh),
                rate: 0.0,
                ..Default::default()
            },
            Trail3d::default(),
            Trail3dSource::default(),
        ))
        .id();
    let authored = world
        .spawn((ParticleEmitter3dSource::default(), Trail3dSource::default()))
        .id();
    world.get_mut::<ParticleEmitter3d>(root).unwrap().burst(2);
    app.update_with_delta(Duration::from_millis(10)).unwrap();
    let world = app.world_mut().unwrap();
    let ParticleShape3d::Mesh(original) =
        &world.get::<ParticleEmitter3d>(root).unwrap().settings.shape
    else {
        panic!("mesh was not hydrated")
    };
    let original = Arc::clone(original);
    let points = world.get::<Trail3d>(root).unwrap().point_count();
    assert!(points > 0);
    assert_eq!(
        world.get::<ParticleEmitter3d>(root).unwrap().live_count(),
        2
    );
    publish_fixture(world, mesh_handle, original.as_ref().clone());
    crate::authored::hydrate(world, &mut snapshots);
    let ParticleShape3d::Mesh(mesh) = &world.get::<ParticleEmitter3d>(root).unwrap().settings.shape
    else {
        panic!("mesh was not hydrated")
    };
    assert!(!Arc::ptr_eq(mesh, &original));
    world.get_mut::<ParticleEmitter3dSource>(root).unwrap().drag = 0.5;
    world.get_mut::<Trail3dSource>(root).unwrap().min_distance = 0.1;
    crate::authored::hydrate(world, &mut snapshots);
    let emitter = world.get::<ParticleEmitter3d>(root).unwrap();
    assert_eq!(emitter.live_count(), 2);
    assert_eq!(emitter.settings.drag, 0.5);
    assert_eq!(world.get::<Trail3d>(root).unwrap().point_count(), points);
    assert_eq!(
        world.get::<Trail3d>(root).unwrap().settings.min_distance,
        0.1
    );
    for entity in [root, authored] {
        world
            .entity_mut(entity)
            .remove::<(ParticleEmitter3dSource, Trail3dSource)>();
    }
    crate::authored::hydrate(world, &mut snapshots);
    assert!(world.get::<ParticleEmitter3d>(root).is_some());
    assert!(world.get::<Trail3d>(root).is_some());
    assert!(world.get::<ParticleEmitter3d>(authored).is_none());
    assert!(world.get::<Trail3d>(authored).is_none());
}

#[test]
fn budget_filters_before_selecting_priority_then_entity() {
    let mut world = World::new();
    let entities: Vec<_> = [9, 0, 4, 4, 6]
        .into_iter()
        .map(|priority| {
            world
                .spawn((Billboard3d::default(), VfxPriority(priority)))
                .id()
        })
        .collect();
    let mut scene = VfxScene::default();
    let mut queries = VfxQueries::default();
    for _ in 0..2 {
        scene.capture_eligible(
            &world,
            RenderLayers::DEFAULT,
            &mut queries,
            2,
            &|id, _, bounds| id != entities[0] && bounds.is_some(),
        );
        assert_eq!(
            scene.styles.iter().map(|s| s.entity).collect::<Vec<_>>(),
            [entities[4], entities[2].min(entities[3])]
        );
        assert_eq!(
            scene.stats,
            VfxBudgetStats {
                filtered: 1,
                captured: 2,
                capture_dropped: 2,
                ..Default::default()
            }
        );
        world.entity_mut(entities[2]).insert(VfxBlend3d::default());
    }
}

#[test]
fn fixed_replay_restores_pool_and_leaves_presentation_edits_alone() {
    use nara_app::FixedCheckpoint;
    let mut p = ParticleEmitter3d::default();
    p.clock = crate::ParticleClockPolicy3d::FixedDeterministic;
    p.settings.seed = 42;
    p.burst(3);
    p.advance(Affine3A::IDENTITY, 0.125);
    let saved = p.clone();
    let state = p.fixed_state();
    let copied = state;
    p.settings.gravity = Vec3::Y;
    p.settings.soft_depth = 9.;
    p.advance(Affine3A::IDENTITY, 0.125);
    assert!(!p.same_fixed_state(&saved));
    p.restore(&saved);
    assert_eq!(p.fixed_state(), copied);
    assert_eq!(p.settings.soft_depth, 9.);
    p.clear();
    assert_eq!(p.fixed_state().sequence, state.sequence);
    p.restart_from_seed();
    p.burst(3);
    p.advance(Affine3A::IDENTITY, 0.125);
    assert_eq!(p.fixed_state(), copied);
}
#[test]
fn fixed_particles_ignore_presentation_only_frames() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    install(&mut app).unwrap();
    let mut p = emitter();
    p.burst(1);
    p.clock = crate::ParticleClockPolicy3d::FixedDeterministic;
    let id = app.world_mut().unwrap().spawn(p).id();
    app.update_with_delta(Duration::from_millis(1)).unwrap();
    assert_eq!(
        app.world()
            .get::<ParticleEmitter3d>(id)
            .unwrap()
            .live_count(),
        0
    );
    app.update_with_delta(Duration::from_millis(20)).unwrap();
    let state = app
        .world()
        .get::<ParticleEmitter3d>(id)
        .unwrap()
        .fixed_state();
    assert_eq!(state.count, 1);
    assert_eq!(
        state.elapsed,
        app.world()
            .resource::<nara_app::FixedTime>()
            .elapsed_seconds()
    );
}
#[test]
fn blade_sampling_cuts_invalid_teleported_paused_and_rebound_sockets() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    install(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    let root = world.spawn(Transform::default()).id();
    let tip = world.spawn(Transform::from_translation(Vec3::X)).id();
    let blade = world
        .spawn(BladeTrail3d {
            root_socket: Some(root),
            tip_socket: Some(tip),
            max_angle_radians: 0.4,
            teleport_distance: 3.,
            ..Default::default()
        })
        .id();
    let tick = |app: &mut App, pos| {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(tip)
            .unwrap()
            .translation = pos;
        app.update_with_delta(Duration::from_millis(5)).unwrap();
    };
    tick(&mut app, Vec3::X);
    tick(&mut app, Vec3::Y);
    let history = &app
        .world()
        .get::<blade::BladeHistory>(blade)
        .unwrap()
        .points;
    assert_eq!(history.len(), 5);
    assert_eq!(history[4].axis, Vec3::Y * 0.5);
    for (a, b) in history.iter().zip(history.iter().skip(1)) {
        assert!(!b.cut);
        assert!(a.axis.angle_between(b.axis) < 0.401);
    }
    for bad in [Vec3::ZERO, Vec3::splat(f32::NAN), Vec3::X * 100.] {
        tick(&mut app, bad);
        tick(&mut app, Vec3::X);
        assert!(
            app.world()
                .get::<blade::BladeHistory>(blade)
                .unwrap()
                .points
                .back()
                .unwrap()
                .cut
        );
    }
    app.world_mut()
        .unwrap()
        .get_mut::<BladeTrail3d>(blade)
        .unwrap()
        .emitting = false;
    tick(&mut app, Vec3::Y);
    app.world_mut()
        .unwrap()
        .get_mut::<BladeTrail3d>(blade)
        .unwrap()
        .emitting = true;
    tick(&mut app, Vec3::Y);
    assert!(
        app.world()
            .get::<blade::BladeHistory>(blade)
            .unwrap()
            .points
            .back()
            .unwrap()
            .cut
    );
    let other = app.world_mut().unwrap().spawn(Transform::default()).id();
    app.world_mut()
        .unwrap()
        .get_mut::<BladeTrail3d>(blade)
        .unwrap()
        .root_socket = Some(other);
    tick(&mut app, Vec3::X);
    assert!(
        app.world()
            .get::<blade::BladeHistory>(blade)
            .unwrap()
            .points
            .back()
            .unwrap()
            .cut
    );
}
#[test]
fn nvfx_hydration_is_atomic_and_reuses_the_running_stream() {
    use nara_asset::{
        AssetPlugin, AssetProductRef, AssetServer, VfxEffect3dAsset, VfxEffect3dDescriptor,
        VfxEmitterDef3d, VfxParameterDecl3d, VfxParameterValue3d,
    };
    use nara_scene::components::VfxEffect3dSource;
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, crate::Vfx3dSimulationPlugin))
        .unwrap();
    let effect = AssetProductRef::primary("0193f601-2100-7000-8000-000000000001".parse().unwrap());
    let w = app.world_mut().unwrap();
    let handle = w
        .resource_mut::<AssetServer>()
        .reserve_product::<VfxEffect3dAsset>(effect)
        .unwrap();
    let asset = VfxEffect3dAsset::new(VfxEffect3dDescriptor {
        emitters: vec![VfxEmitterDef3d::default()],
        parameters: vec![VfxParameterDecl3d {
            name: "spawn_rate".into(),
            default: VfxParameterValue3d::Float { value: 23. },
        }],
        ..Default::default()
    })
    .unwrap();
    let bytes = asset.encode_cooked().unwrap();
    publish_fixture(w, handle, VfxEffect3dAsset::from_cooked(&bytes).unwrap());
    let owner = w
        .spawn(VfxEffect3dSource {
            effect,
            playing: true,
            seed_override: None,
            parameter_overrides: Default::default(),
        })
        .id();
    let mut scratch = vec![];
    crate::effect::sync(w, &mut scratch, &mut None, &mut Default::default());
    let child = w
        .get::<crate::VfxEffect3dInstance>(owner)
        .unwrap()
        .emitters()[0];
    let generation = w
        .get::<GpuParticlePlayback>(child)
        .unwrap()
        .generation(nara_render_data::GpuParticleDimension::ThreeD)
        .clone();
    for value in [
        VfxParameterValue3d::Float { value: 42. },
        VfxParameterValue3d::Uint { value: 12 },
    ] {
        w.get_mut::<VfxEffect3dSource>(owner)
            .unwrap()
            .parameter_overrides
            .insert("spawn_rate".into(), value);
        crate::effect::sync(w, &mut scratch, &mut None, &mut Default::default());
        assert_eq!(
            w.get::<GpuParticleEmitter3d>(child).unwrap().spawn_rate,
            42.
        );
        assert!(Arc::ptr_eq(
            &generation,
            w.get::<GpuParticlePlayback>(child)
                .unwrap()
                .generation(nara_render_data::GpuParticleDimension::ThreeD)
        ));
    }
    w.get_mut::<VfxEffect3dSource>(owner)
        .unwrap()
        .parameter_overrides
        .clear();
    let mut damaged = child;
    for playing in [false, true] {
        if playing {
            w.entity_mut(damaged)
                .remove::<nara_render_data_3d::gpu_particles3d::GpuParticleSpawnClock>();
            publish_fixture(w, handle, VfxEffect3dAsset::from_cooked(&bytes).unwrap());
        } else {
            w.entity_mut(damaged).remove::<GpuParticlePlayback>();
        }
        w.get_mut::<VfxEffect3dSource>(owner).unwrap().playing = playing;
        crate::effect::sync(w, &mut scratch, &mut None, &mut Default::default());
        assert!(w.get_entity(damaged).is_err());
        damaged = w
            .get::<crate::VfxEffect3dInstance>(owner)
            .unwrap()
            .emitters()[0];
        assert_eq!(
            w.get::<GpuParticlePlayback>(damaged).unwrap().is_playing(),
            playing
        );
        assert!(
            w.get::<nara_render_data_3d::gpu_particles3d::GpuParticleSpawnClock>(damaged)
                .is_some()
        );
    }
    w.entity_mut(owner).remove::<VfxEffect3dSource>();
    crate::effect::sync(w, &mut scratch, &mut None, &mut Default::default());
    assert!(w.get_entity(child).is_err());
    assert!(w.get_entity(damaged).is_err());
}

#[test]
fn fixed_bursts_replay_on_restart_and_do_not_repeat_at_boundaries() {
    use nara_asset::vfx::{VfxBurst3d, VfxEmitterDef3d};
    let mut p = ParticleEmitter3d::default();
    p.settings.rate = 0.;
    p.configure_births(&VfxEmitterDef3d {
        bursts: vec![
            VfxBurst3d { time: 0., count: 1 },
            VfxBurst3d {
                time: 0.1,
                count: 2,
            },
        ],
        ..Default::default()
    });
    for _ in 0..2 {
        // Hit the authored f32 timestamp exactly, then repeat with the f64
        // decimal just before it to catch premature rounding.
        for count in [1, 3, 3] {
            p.advance(nara_core::Affine3A::IDENTITY, f64::from(0.05_f32));
            assert_eq!(p.live_count(), count);
        }
        p.restart_from_seed();
        for count in [1, 1, 3, 3] {
            p.advance(Affine3A::IDENTITY, 0.05);
            assert_eq!(p.live_count(), count);
        }
        p.restart_from_seed();
    }
}

#[test]
fn blade_uuid_rebinding_cuts_but_world_rebasing_preserves_the_strip() {
    use nara_scene::{
        EntityIdentity, FloatingOrigin3d, FloatingOriginSettings3d, components::BladeTrail3dSource,
    };
    let mut app = App::new();
    app.add_plugins((
        nara_asset::AssetPlugin,
        SpatialPlugin,
        crate::Vfx3dSimulationPlugin,
    ))
    .unwrap();
    let root_socket = nara_core::EntityUuid::try_from_bytes([1; 16]).unwrap();
    let tip_socket = nara_core::EntityUuid::try_from_bytes([2; 16]).unwrap();
    let w = app.world_mut().unwrap();
    w.resource_mut::<FloatingOriginSettings3d>()
        .rebase_threshold = 32.;
    let anchor = w.spawn((FloatingOrigin3d, Transform::default())).id();
    let root = w
        .spawn((EntityIdentity(root_socket), Transform::default()))
        .id();
    let tip = w
        .spawn((
            EntityIdentity(tip_socket),
            Transform::from_translation(Vec3::X),
        ))
        .id();
    let id = w
        .spawn(BladeTrail3dSource {
            root_socket,
            tip_socket,
            lifetime: 1.,
            min_distance: 0.01,
            max_angle_radians: 0.5,
            teleport_distance: 2.,
            max_points: 16,
            color: Color::WHITE,
            emitting: true,
            soft_depth: 0.,
            blend: Default::default(),
            lit: false,
            texture: None,
        })
        .id();
    let tick = |app: &mut App| app.update_with_delta(Duration::from_millis(20)).unwrap();
    tick(&mut app);
    let w = app.world_mut().unwrap();
    assert_eq!(w.get::<BladeTrail3d>(id).unwrap().root_socket, Some(root));
    w.get_mut::<Transform>(anchor).unwrap().translation = Vec3::X * 128.;
    for socket in [root, tip] {
        w.get_mut::<Transform>(socket).unwrap().translation += Vec3::Y;
    }
    tick(&mut app);
    let w = app.world_mut().unwrap();
    let points = &w.get::<blade::BladeHistory>(id).unwrap().points;
    assert_eq!(points.len(), 2);
    assert_eq!(points[0].center, Vec3::X * -127.5);
    assert_eq!(points[1].center, points[0].center + Vec3::Y);
    assert!(!points[1].cut);
    w.despawn(tip);
    let replacement = w
        .spawn((
            EntityIdentity(tip_socket),
            Transform::from_translation(Vec3::new(-127., 1., 0.)),
        ))
        .id();
    tick(&mut app);
    let w = app.world();
    assert_eq!(
        w.get::<BladeTrail3d>(id).unwrap().tip_socket,
        Some(replacement)
    );
    assert!(
        w.get::<blade::BladeHistory>(id)
            .unwrap()
            .points
            .back()
            .unwrap()
            .cut
    );
    let source = app
        .world_mut()
        .unwrap()
        .entity_mut(id)
        .take::<BladeTrail3dSource>()
        .unwrap();
    tick(&mut app);
    app.world_mut().unwrap().entity_mut(id).insert(source);
    tick(&mut app);
    assert_eq!(
        app.world()
            .get::<blade::BladeHistory>(id)
            .unwrap()
            .points
            .len(),
        1
    );
}

#[test]
fn fixed_checkpoint_restores_effective_clock_and_component_presence() {
    use crate::{
        ParticleClockPolicy3d::{FixedDeterministic, Presentation},
        ParticleInteractions3d,
    };
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    install(&mut app).unwrap();
    let mut p = emitter();
    p.clock = FixedDeterministic;
    let id = app.world_mut().unwrap().spawn(p).id();
    let encode = |app: &App| {
        let mut out = nara_app::FixedBytes::new(&|_| Some(0));
        app.encode_fixed_checkpoints(&[id], &mut out);
        out.finish()
    };
    let bare = app.capture_fixed_timeline().unwrap();
    let bytes = encode(&app);
    app.world_mut()
        .unwrap()
        .entity_mut(id)
        .insert(ParticleInteractions3d {
            clock: FixedDeterministic,
            ..Default::default()
        });
    assert_ne!(bytes, encode(&app));
    app.restore_fixed_timeline(&bare).unwrap();
    assert!(app.world().get::<ParticleInteractions3d>(id).is_none());
    assert_eq!(bytes, encode(&app));
    let w = app.world_mut().unwrap();
    w.get_mut::<ParticleEmitter3d>(id).unwrap().clock = Presentation;
    w.entity_mut(id).insert(ParticleInteractions3d {
        clock: FixedDeterministic,
        ..Default::default()
    });
    let snapshot = app.capture_fixed_timeline().unwrap();
    let bytes = encode(&app);
    for remove in [false, true] {
        let w = app.world_mut().unwrap();
        if remove {
            w.entity_mut(id).remove::<ParticleInteractions3d>();
        } else {
            w.get_mut::<ParticleInteractions3d>(id).unwrap().clock = Presentation;
        }
        app.restore_fixed_timeline(&snapshot).unwrap();
        assert_eq!(encode(&app), bytes);
        assert_eq!(
            app.world().get::<ParticleInteractions3d>(id).unwrap().clock,
            FixedDeterministic
        );
    }
}

#[test]
fn blade_pause_cuts_without_aging_and_removal_clears_samples() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    install(&mut app).unwrap();
    let w = app.world_mut().unwrap();
    let root = w.spawn(Transform::default()).id();
    let tip = w.spawn(Transform::from_translation(Vec3::X)).id();
    let blade = BladeTrail3d {
        root_socket: Some(root),
        tip_socket: Some(tip),
        ..Default::default()
    };
    let id = w.spawn(blade.clone()).id();
    app.update_with_delta(Duration::from_millis(5)).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(tip)
        .unwrap()
        .translation = Vec3::Y;
    app.update_with_delta(Duration::ZERO).unwrap();
    let points = &app.world().get::<blade::BladeHistory>(id).unwrap().points;
    assert_eq!(points.len(), 1);
    assert_eq!(points[0].age, 0.);
    app.update_with_delta(Duration::from_millis(5)).unwrap();
    let w = app.world_mut().unwrap();
    let points = &w.get::<blade::BladeHistory>(id).unwrap().points;
    assert_eq!(points.len(), 2);
    assert!(points[1].cut);
    w.entity_mut(id).remove::<BladeTrail3d>().insert(blade);
    assert!(w.get::<blade::BladeHistory>(id).unwrap().points.is_empty());
}

#[test]
fn camera_hydration_releases_only_its_own_binding() {
    use crate::ParticleInteractions3d;
    let mut world = World::new();
    let uuid = nara_core::EntityUuid::try_from_bytes([9; 16]).unwrap();
    let camera = world.spawn(nara_scene::EntityIdentity(uuid)).id();
    let manual = world.spawn_empty().id();
    let e = world.spawn(GpuParticleEmitter3d::default()).id();
    for (remove, override_camera) in [(false, false), (true, false), (true, true)] {
        world.entity_mut(e).insert(ParticleInteractions3d {
            collision_camera: Some(uuid),
            ..Default::default()
        });
        crate::authored::hydrate(&mut world, &mut Default::default());
        assert_eq!(
            world
                .get::<GpuParticleEmitter3d>(e)
                .unwrap()
                .collision_camera,
            Some(camera)
        );
        if override_camera {
            world
                .get_mut::<GpuParticleEmitter3d>(e)
                .unwrap()
                .collision_camera = Some(manual);
        }
        if remove {
            world.entity_mut(e).remove::<ParticleInteractions3d>();
        } else {
            world
                .get_mut::<ParticleInteractions3d>(e)
                .unwrap()
                .collision_camera = None;
        }
        crate::authored::hydrate(&mut world, &mut Default::default());
        assert_eq!(
            world
                .get::<GpuParticleEmitter3d>(e)
                .unwrap()
                .collision_camera,
            override_camera.then_some(manual)
        );
    }
}

#[test]
fn nvfx_switch_restarts_and_removed_instance_reaps_the_entire_old_family() {
    use nara_asset::{AssetPlugin, AssetProductRef, AssetServer, vfx::*};
    use nara_render_data_3d::gpu_particles3d::GpuParticleSpawnClock;
    use nara_scene::components::VfxEffect3dSource;
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, crate::Vfx3dSimulationPlugin))
        .unwrap();
    let products = [1, 2, 3].map(|n| {
        AssetProductRef::primary(format!("0193f601-2100-7000-8000-{n:012}").parse().unwrap())
    });
    let w = app.world_mut().unwrap();
    for (i, effect) in products.into_iter().enumerate() {
        let h = w
            .resource_mut::<AssetServer>()
            .reserve_product::<VfxEffect3dAsset>(effect)
            .unwrap();
        let mut emitters = vec![VfxEmitterDef3d {
            name: "sparks".into(),
            spawn_rate: 0.,
            bursts: vec![
                VfxBurst3d {
                    time: 0.,
                    count: i as u32 + 1,
                },
                VfxBurst3d {
                    time: 0.03,
                    count: 5,
                },
            ],
            ..Default::default()
        }];
        if i < 2 {
            emitters.insert(
                0,
                VfxEmitterDef3d {
                    name: "impact".into(),
                    ..Default::default()
                },
            );
        }
        publish_fixture(
            w,
            h,
            VfxEffect3dAsset::new(VfxEffect3dDescriptor {
                emitters,
                ..Default::default()
            })
            .unwrap(),
        );
    }
    let id = w
        .spawn(VfxEffect3dSource {
            effect: products[0],
            playing: true,
            seed_override: None,
            parameter_overrides: Default::default(),
        })
        .id();
    let mut previous = vec![];
    for (i, product) in products.into_iter().enumerate() {
        let w = app.world_mut().unwrap();
        if i == 2 {
            w.entity_mut(id).remove::<crate::VfxEffect3dInstance>();
        }
        w.get_mut::<VfxEffect3dSource>(id).unwrap().effect = product;
        app.update_with_delta(Duration::from_millis(20)).unwrap();
        let w = app.world();
        for child in previous {
            assert!(w.get_entity(child).is_err());
        }
        let live = w.get::<crate::VfxEffect3dInstance>(id).unwrap();
        let sparks = live.emitter_by_name("sparks").unwrap();
        assert_eq!(live.emitter_by_name("impact").is_some(), i < 2);
        assert_eq!(
            w.get::<GpuParticleSpawnClock>(sparks).unwrap().current,
            i as u32 + 1
        );
        previous = live.emitters().to_vec();
    }
    // Exercise the scheduling guard independently of the normal hydration sweep.
    use nara_ecs::bevy_ecs::system::RunSystemOnce;
    let w = app.world_mut().unwrap();
    let live = previous[0];
    let family = *w.get::<crate::effect::Family>(live).unwrap();
    let stale = [0, u32::MAX].map(|index| {
        let e = w
            .spawn((
                GpuParticleEmitter3d::default(),
                crate::effect::Family { index, ..family },
                crate::effect::BurstCursor::default(),
            ))
            .id();
        let mut clock = w.get_mut::<GpuParticleSpawnClock>(e).unwrap();
        clock.delta_seconds = 0.02;
        clock.elapsed_seconds = 0.04;
        e
    });
    w.run_system_once(crate::effect::gpu_bursts).unwrap();
    for e in stale {
        assert_eq!(w.get::<GpuParticleSpawnClock>(e).unwrap().current, 0);
    }
    crate::effect::sync(w, &mut vec![], &mut None, &mut Default::default());
    assert!(stale.iter().all(|&e| w.get_entity(e).is_err()));
    assert!(w.get_entity(live).is_ok());
}

#[test]
fn nvfx_waits_for_both_mesh_and_atlas_and_rejects_baked_overrides() {
    use nara_asset::{
        AssetPlugin, AssetProductRef, AssetServer, Assets,
        image::{ImageColorSpace, ImageExtent, ImageFormat},
        vfx::*,
    };
    use nara_scene::components::VfxEffect3dSource;
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, crate::Vfx3dSimulationPlugin))
        .unwrap();
    let [effect, mesh, atlas] = [1, 2, 3].map(|n| {
        AssetProductRef::primary(format!("0193f601-2100-7000-8000-{n:012}").parse().unwrap())
    });
    let w = app.world_mut().unwrap();
    let h = w
        .resource_mut::<AssetServer>()
        .reserve_product::<VfxEffect3dAsset>(effect)
        .unwrap();
    let mh = w
        .resource_mut::<AssetServer>()
        .reserve_product::<MeshAsset>(mesh)
        .unwrap();
    w.init_resource::<Assets<ImageAsset>>();
    let ah = w
        .resource_mut::<AssetServer>()
        .reserve_product::<ImageAsset>(atlas)
        .unwrap();
    let mut d = VfxEffect3dDescriptor {
        emitters: vec![VfxEmitterDef3d::default()],
        parameters: ["intensity", "Emitter.spawn_rate"]
            .map(|name| VfxParameterDecl3d {
                name: name.into(),
                default: VfxParameterValue3d::Float { value: 11. },
            })
            .into(),
        ..Default::default()
    };
    publish_fixture(w, h, VfxEffect3dAsset::new(d.clone()).unwrap());
    let id = w
        .spawn(VfxEffect3dSource {
            effect,
            playing: true,
            seed_override: None,
            parameter_overrides: Default::default(),
        })
        .id();
    let sync =
        |w: &mut World| crate::effect::sync(w, &mut vec![], &mut None, &mut Default::default());
    sync(w);
    let old = w.get::<crate::VfxEffect3dInstance>(id).unwrap();
    let digest = old.digest;
    let child = old.emitters()[0];
    d.emitters[0].renderer = VfxRendererKind3d::Mesh;
    d.emitters[0].mesh = Some(mesh);
    d.emitters.push(VfxEmitterDef3d {
        name: "atlas".into(),
        renderer: VfxRendererKind3d::Atlas,
        texture: Some(atlas),
        ..Default::default()
    });
    publish_fixture(w, h, VfxEffect3dAsset::new(d).unwrap());
    for step in 0..3 {
        sync(w);
        let live = w.get::<crate::VfxEffect3dInstance>(id).unwrap();
        assert_eq!(live.digest, digest);
        assert_eq!(live.emitters(), [child]);
        assert_eq!(
            w.get::<GpuParticleEmitter3d>(child).unwrap().spawn_rate,
            11.
        );
        if step == 0 {
            publish_fixture(
                w,
                mh,
                MeshAsset::new(
                    vec![Vec3::ZERO, Vec3::X, Vec3::Y],
                    vec![0, 1, 2],
                    MeshAttributes::default(),
                )
                .unwrap(),
            );
        }
        if step == 1 {
            publish_fixture(
                w,
                ah,
                ImageAsset::new(
                    ImageExtent::new(1, 1),
                    ImageFormat::Rgba8,
                    ImageColorSpace::Linear,
                    vec![255; 4],
                )
                .unwrap(),
            );
            let saved = w.resource_mut::<Assets<MeshAsset>>().remove(mh).unwrap();
            sync(w);
            let live = w.get::<crate::VfxEffect3dInstance>(id).unwrap();
            assert_eq!((live.digest, live.emitters()), (digest, [child].as_slice()));
            publish_fixture(w, mh, saved);
            w.get_mut::<VfxEffect3dSource>(id)
                .unwrap()
                .parameter_overrides
                .insert(
                    "intensity".into(),
                    VfxParameterValue3d::Float { value: 42. },
                );
        }
    }
    w.get_mut::<VfxEffect3dSource>(id)
        .unwrap()
        .parameter_overrides
        .clear();
    // A failed refresh still exposes its previous value. It must not publish a new family.
    let mut states = w.remove_resource::<nara_asset::AssetStates>().unwrap();
    let mut events = nara_asset::AssetEvents::new();
    let mut images = w.resource_mut::<Assets<ImageAsset>>();
    let image = images.remove(ah).unwrap();
    images
        .commit_loaded(ah, image.clone(), &mut states, &mut events)
        .unwrap();
    images
        .record_reload_failure(ah, &mut states, &mut events, "atlas failed")
        .unwrap();
    w.insert_resource(states);
    sync(w);
    assert_eq!(
        w.get::<crate::VfxEffect3dInstance>(id).unwrap().digest,
        digest
    );
    let mut states = w.remove_resource::<nara_asset::AssetStates>().unwrap();
    w.resource_mut::<Assets<ImageAsset>>()
        .commit_loaded(ah, image, &mut states, &mut events)
        .unwrap();
    w.insert_resource(states);
    let mut source = w.get_mut::<VfxEffect3dSource>(id).unwrap();
    source.parameter_overrides.insert(
        "Emitter.spawn_rate".into(),
        VfxParameterValue3d::Float { value: 42. },
    );
    sync(w);
    let live = w.get::<crate::VfxEffect3dInstance>(id).unwrap();
    assert_eq!(live.emitters().len(), 2);
    assert_eq!(
        w.get::<GpuParticleEmitter3d>(live.emitters()[0])
            .unwrap()
            .spawn_rate,
        42.
    );
}

#[test]
fn invalid_steps_preserve_particles_pending_bursts_and_trails() {
    let mut p = emitter();
    p.burst(1);
    p.advance(Affine3A::IDENTITY, 0.);
    p.burst(2);
    let mut trail = Trail3d::default();
    trail.advance(Vec3::ZERO, 0.);
    let before = p.fixed_state();
    for delta in [-1., f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        p.advance(Affine3A::from_translation(Vec3::Y), f64::from(delta));
        trail.advance(Vec3::Y, delta);
        assert_eq!(p.fixed_state(), before);
        assert_eq!(trail.point_count(), 1);
        assert_eq!(trail.points()[0].age, 0.);
    }
    p.advance(Affine3A::IDENTITY, 0.);
    assert_eq!(p.live_count(), 3);
}

#[test]
fn reinserted_manual_decal_survives_source_deletion() {
    use nara_scene::components::Decal3dSource;
    let mut w = World::new();
    let e = w.spawn(Decal3dSource::default()).id();
    let sync = |w: &mut World| crate::authored::hydrate(w, &mut Default::default());
    sync(&mut w);
    assert!(w.get::<Decal3d>(e).is_some());
    assert!(w.get::<DecalPbrMaterial3d>(e).is_some());
    w.entity_mut(e).remove::<Decal3d>().insert(Decal3d {
        order: 73,
        ..Default::default()
    });
    sync(&mut w);
    w.entity_mut(e).remove::<Decal3dSource>();
    sync(&mut w);
    assert_eq!(w.get::<Decal3d>(e).unwrap().order, 73);
    assert!(w.get::<DecalPbrMaterial3d>(e).is_none());
}

#[test]
fn fixed_restore_preserves_new_interactions_and_compares_nan_bits() {
    use crate::{
        ParticleAttractor3d, ParticleClockPolicy3d, ParticleCollider3d, ParticleInteractions3d,
        SubEmitterRule3d, SubEmitterTrigger3d,
    };
    use nara_app::FixedCheckpoint;
    let mut p = emitter();
    p.clock = ParticleClockPolicy3d::FixedDeterministic;
    p.settings.rate = f32::NAN;
    p.emission_shape = EmissionShape3d::Sphere {
        radius: f32::NAN,
        surface_only: true,
    };
    let saved = p.clone();
    assert!(p.same_fixed_state(&saved));
    p.settings.rate = 1.;
    assert!(!p.same_fixed_state(&saved));
    let mut world = World::new();
    let id = world.spawn(p).id();
    let payload = ParticleInteractions3d {
        clock: ParticleClockPolicy3d::FixedDeterministic,
        colliders: vec![ParticleCollider3d::Sphere {
            center: Vec3::X,
            radius: 1.,
        }],
        attractors: vec![ParticleAttractor3d::Directional {
            direction: Vec3::Y,
            strength: 2.,
        }],
        sub_emitters: vec![SubEmitterRule3d {
            trigger: SubEmitterTrigger3d::OnDeath,
            emitter: 0,
            spawn_count: 7,
            cooldown: 0.,
        }],
        collision_camera: Some(nara_core::EntityUuid::try_from_bytes([9; 16]).unwrap()),
    };
    for _ in 0..2 {
        let restore = ParticleEmitter3d::capture_related(&world, &[id]);
        world.entity_mut(id).insert(ParticleInteractions3d {
            clock: ParticleClockPolicy3d::Presentation,
            ..payload.clone()
        });
        restore(&mut world);
        assert_eq!(world.get::<ParticleInteractions3d>(id), Some(&payload));
    }
}

#[test]
fn interaction_rebase_moves_positions_and_plane_but_preserves_exempt_domain() {
    use crate::{ParticleAttractor3d as A, ParticleCollider3d as C, ParticleInteractions3d};
    use nara_scene::{FloatingOrigin3d, spatial::OriginExempt};
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    install(&mut app).unwrap();
    let w = app.world_mut().unwrap();
    let shift = Vec3::X * 4096.;
    w.spawn((FloatingOrigin3d, Transform::from_translation(shift)));
    let payload = |o: Vec3| ParticleInteractions3d {
        colliders: vec![
            C::Sphere {
                center: o,
                radius: 1.,
            },
            C::Plane {
                normal: Vec3::X,
                distance: o.x,
            },
            C::Box {
                center: o,
                half_extents: Vec3::ONE,
            },
            C::Capsule {
                start: o,
                end: o + Vec3::Y,
                radius: 0.1,
            },
        ],
        attractors: vec![
            A::Point {
                position: o,
                radius: 5.,
                strength: 1.,
            },
            A::Vortex {
                center: o,
                axis: Vec3::Z,
                radius: 1.,
                strength: 1.,
            },
            A::Directional {
                direction: Vec3::X,
                strength: 1.,
            },
        ],
        ..Default::default()
    };
    let local = w.spawn((Transform::default(), payload(shift))).id();
    let fixed = w.spawn((OriginExempt, payload(shift))).id();
    #[cfg(feature = "wgpu")]
    w.insert_resource(crate::StaticSdfVolume3d {
        dimensions: [1; 3],
        samples: vec![0].into(),
        world_to_uv: nara_core::Mat4::from_translation(-shift),
    });
    app.update_with_delta(Duration::from_millis(10)).unwrap();
    let w = app.world();
    assert_eq!(
        w.get::<ParticleInteractions3d>(local),
        Some(&payload(Vec3::ZERO))
    );
    assert_eq!(
        w.get::<ParticleInteractions3d>(fixed),
        Some(&payload(shift))
    );
    #[cfg(feature = "wgpu")]
    assert_eq!(
        w.resource::<crate::StaticSdfVolume3d>().world_to_uv,
        nara_core::Mat4::IDENTITY
    );
}

#[test]
fn blade_capture_filters_invisible_history_and_honors_blend_override() {
    let mut world = World::new();
    let id = world
        .spawn((
            BladeTrail3d {
                blend: VfxBlendMode::Alpha,
                ..Default::default()
            },
            VfxBlend3d(VfxBlendMode::Additive),
        ))
        .id();
    for (center, age) in [(Vec3::ZERO, 2.), (Vec3::Y, 0.)] {
        world
            .get_mut::<blade::BladeHistory>(id)
            .unwrap()
            .points
            .push_back(blade::Sample {
                center,
                age,
                axis: Vec3::X,
                cut: false,
            });
    }
    let mut scene = VfxScene::default();
    scene.capture(&world, RenderLayers::ALL);
    assert_eq!(scene.styles[0].blend, VfxBlendMode::Additive);
    let VfxGeometry::Ribbon { start, end } = scene.items[0].geometry else {
        panic!("missing ribbon")
    };
    assert_eq!([start.v, end.v], [1., 0.]);
    for (lifetime, alpha) in [(0., 1.), (f32::NAN, 1.), (1., 0.)] {
        {
            let mut blade = world.get_mut::<BladeTrail3d>(id).unwrap();
            blade.lifetime = lifetime;
            blade.color.a = alpha;
        }
        scene.capture(&world, RenderLayers::ALL);
        assert!(scene.items.is_empty());
    }
}
