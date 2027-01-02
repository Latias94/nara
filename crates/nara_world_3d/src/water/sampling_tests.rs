use std::time::Duration;

use nara_app::{App, VirtualTime};
use nara_core::{Affine3A, Vec2, Vec3};
use nara_ecs::{ChildOf, Disabled, World};
use nara_render_data_3d::world3d::Gerstner;
use nara_scene::{
    FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d,
    spatial::{GlobalTransform, OriginExempt, SpatialPlugin, Transform},
};

use crate::gpu::Surface;

use super::{Water3d, foam::FoamPosePath, water_elapsed_from_time};

#[test]
fn water_and_fft_shader_buffer_layouts_match_rust() {
    use crate::shader::builtin::{FFT_OCEAN_3D, WATER_3D};

    fn check(module: &naga::Module, binding: u32, size: usize, offsets: &[u32]) {
        let global = module
            .global_variables
            .iter()
            .map(|(_, global)| global)
            .find(|global| {
                global
                    .binding
                    .is_some_and(|slot| slot.group == 0 && slot.binding == binding)
            })
            .unwrap();
        let mut layout = &module.types[global.ty].inner;
        if let naga::TypeInner::Array { base, stride, .. } = *layout {
            assert_eq!(stride as usize, size);
            layout = &module.types[base].inner;
        }
        let naga::TypeInner::Struct { members, span } = layout else {
            panic!("expected a struct at binding {binding}");
        };
        assert_eq!(*span as usize, size);
        assert!(
            members
                .iter()
                .map(|member| member.offset)
                .eq(offsets.iter().copied())
        );
    }

    let water = naga::front::wgsl::parse_str(WATER_3D()).unwrap();
    let fft = naga::front::wgsl::parse_str(FFT_OCEAN_3D()).unwrap();
    check(
        &water,
        0,
        size_of::<super::WaterUniform>(),
        &[
            0,
            64,
            112,
            160,
            192,
            208,
            224,
            240,
            288,
            448,
            464,
            480,
            496,
            512,
            528,
            544,
            560,
            576,
            592,
            608,
            624,
            640,
            656,
            672,
            688,
            704,
            720,
            736,
            752,
            768,
            784,
            800,
            804,
            808,
            816,
            832,
            std::mem::offset_of!(super::WaterUniform, jitter_pixels) as u32,
            std::mem::offset_of!(super::WaterUniform, planar_region) as u32,
        ],
    );
    check(
        &fft,
        0,
        size_of::<super::ocean::OceanUniform>(),
        &[0, 4, 8, 12, 16, 24, 28, 32, 36, 48],
    );
    check(
        &fft,
        5,
        size_of::<super::foam::FoamUniform>(),
        &[0, 64, 80, 96, 112, 128, 176, 192],
    );
    for (module, binding) in [(&water, 9), (&fft, 11)] {
        check(
            module,
            binding,
            size_of::<crate::interactors::GpuWorldInteractor3d>(),
            &[0, 16, 32, 48],
        );
    }
}

#[test]
fn subpixel_child_edits_invalidate_foam_even_if_the_global_is_unchanged() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::from_xyz(50_000.0, 0.0, 0.0)).id();
    let node = world.spawn(ChildOf(parent)).id();
    let water = world
        .spawn((
            Water3d::default(),
            ChildOf(node),
            Transform::from_xyz(0.125, 0.0, 0.0),
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let mut path = FoamPosePath::default();
    let surface = |world: &World| {
        let world_from_local = world.get::<GlobalTransform>(water).unwrap().affine();
        Surface {
            origin_exempt: false,
            entity: water,
            component: Water3d::default(),
            world_from_local,
            local_from_world: world_from_local.inverse(),
        }
    };
    let before = surface(app.world());
    let previous = path.capture(app.world(), &before, WorldOriginOffset3d::default());
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(water)
        .unwrap()
        .translation
        .x += 0.0005;
    app.update_with_delta(Duration::ZERO).unwrap();
    let after = surface(app.world());
    assert_eq!(before.world_from_local, after.world_from_local);
    let current = path.capture(app.world(), &after, WorldOriginOffset3d::default());
    assert!(!previous.matches(current));
}

#[test]
fn paused_foam_under_an_exempt_relay_matches_across_committed_and_skipped_rebases() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<FloatingOriginSettings3d>()
        .rebase_threshold = 1.0;
    let anchor = world.spawn(FloatingOrigin3d).id();
    let relay = world.spawn((OriginExempt, Disabled)).id();
    let water = world
        .spawn((
            Water3d::default(),
            Transform::from_xyz(0.125, 0.0, -2.0),
            ChildOf(relay),
        ))
        .id();
    let mut path = FoamPosePath::default();
    let mut capture = |world: &World| {
        let transform = world.get::<GlobalTransform>(water).unwrap().affine();
        let surface = Surface::new(water, Water3d::default(), transform).unwrap();
        path.capture(world, &surface, *world.resource::<WorldOriginOffset3d>())
    };
    app.update_with_delta(Duration::ZERO).unwrap();
    let first = capture(app.world());
    let mut previous = first;
    for (generation, delta) in [(1, Vec3::X * 16.125), (2, Vec3::NEG_Z * 7.5)] {
        app.world_mut()
            .unwrap()
            .entity_mut(anchor)
            .insert(Transform::from_translation(delta));
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        assert_eq!(world.resource::<VirtualTime>().elapsed, Duration::ZERO);
        assert_eq!(
            world.resource::<WorldOriginOffset3d>().generation,
            generation
        );
        let current = capture(world);
        assert!(previous.matches(current));
        assert!(first.matches(current));
        previous = current;
    }

    app.world_mut()
        .unwrap()
        .entity_mut(relay)
        .remove::<OriginExempt>();
    let movable = capture(app.world());
    assert!(!previous.matches(movable));
}

#[test]
fn sample_recovers_displaced_coordinates_height_normal_and_velocity() {
    let water = Water3d {
        wave_amplitude: 0.3,
        ..Default::default()
    };
    let t = 0.75;
    let xz = Vec2::new(1.3, -0.75);
    let waves = Gerstner::new(&water, t);
    let (point, dx, dz, _) = waves.evaluate(xz);
    let transform = Affine3A::from_translation(Vec3::new(4.0, 3.0, -2.0));
    let world = transform.transform_point3(point);
    let sample = water
        .sample_transformed_surface(transform, Vec2::new(world.x, world.z), t)
        .unwrap();
    assert!((sample.height - world.y).abs() < 1e-5);
    assert!(sample.normal.abs_diff_eq(dz.cross(dx).normalize(), 1e-5));
    let before = Gerstner::new(&water, t - 0.001).evaluate(xz).0;
    let after = Gerstner::new(&water, t + 0.001).evaluate(xz).0;
    assert!(sample.velocity.abs_diff_eq((after - before) / 0.002, 1e-4));
}

#[test]
fn sample_rejects_singular_flattened_transform_and_keeps_extreme_time_finite() {
    let water = Water3d {
        wave_amplitude: 0.3,
        ..Default::default()
    };
    let flattened = Affine3A::from_scale(Vec3::new(1.0, 0.0, 1.0));
    assert!(
        water
            .sample_transformed_surface(flattened, Vec2::ZERO, 1.0)
            .is_none()
    );
    let extreme = water.sample_surface(Vec2::new(2.0, -1.0), f32::MAX);
    assert!(extreme.height.is_finite());
    assert!(extreme.normal.is_finite());
    assert!(extreme.velocity.is_finite());
}

#[test]
fn water_clock_tracks_fixed_time_across_discard_excess_hitches() {
    use std::time::Duration;
    let mut app = nara_app::App::new();
    // Default DiscardExcess drops backlog beyond max_steps_per_frame during a 250ms hitch.
    app.update_with_delta(Duration::from_millis(250)).unwrap();
    let world = app.world();
    let real = *world.resource::<nara_app::RealTime>();
    let fixed = *world.resource::<nara_app::FixedTime>();
    let render = *world.resource::<nara_app::RenderTime>();
    let virtual_time = *world.resource::<nara_app::VirtualTime>();
    let settings = *world.resource::<nara_app::RuntimeTimeSettings>();
    assert!(
        virtual_time.elapsed > fixed.elapsed() + Duration::from_millis(100),
        "expected DiscardExcess hitch gap between virtual and fixed clocks"
    );
    let expected = fixed.elapsed().as_secs_f64() + render.remainder().as_secs_f64();
    let captured = nara_render_core::CapturedRenderTime::new(real, virtual_time, render, settings);
    let actual_captured = water_elapsed_from_time(world, Some(captured));
    let actual_world = water_elapsed_from_time(world, None);
    assert!(
        (actual_captured - expected).abs() < 1e-9,
        "{actual_captured} vs {expected}"
    );
    assert!(
        (actual_world - expected).abs() < 1e-9,
        "{actual_world} vs {expected}"
    );
}

#[test]
fn gerstner_height_matches_periodic_uniform_at_a_million_metres() {
    let waves = Gerstner::new(&Water3d::default(), 5.3);
    let xz = Vec2::new(1_000_000., -915_312.5);
    let mut expected = 0.;
    for (i, direction) in [
        Vec2::new(0.8, 0.6),
        Vec2::new(-0.6, 0.8),
        Vec2::new(0.28, -0.96),
    ]
    .into_iter()
    .enumerate()
    {
        let k = waves.frequency * [1., 1.91, 3.23][i];
        let phase = super::periodic_phase(
            f64::from(waves.phase[i]) - f64::from(k) * direction.as_dvec2().dot(xz.as_dvec2()),
        );
        expected -= phase.sin() * waves.amplitude * [0.55, 0.29, 0.16][i];
    }
    assert!((waves.evaluate(xz).0.y - expected).abs() < 1e-6);
}
