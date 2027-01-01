use super::*;
use nara_core::Vec2;
use nara_scene::{EnvironmentHistory3d, WindPhase3d};

#[test]
fn wind_repeats_and_is_continuous_at_tile_boundaries() {
    let wind = WorldWind3d::default();
    let point = Vec2::new(0.0, 8.0);
    let sample = wind.sample_wind(point, 0.0);
    for axis in [Vec2::X, Vec2::Y] {
        assert!(sample.abs_diff_eq(wind.sample_wind(point + wind.noise_scale * axis, 0.0), 1e-5));
        assert!(
            wind.sample_wind(point + 1e-4 * axis, 0.0)
                .abs_diff_eq(wind.sample_wind(point - 1e-4 * axis, 0.0), 1e-3)
        );
    }
    assert_ne!(wind.sample_wind(point, 1.0), sample);
    assert_eq!(
        WorldWind3d { speed: 0.0, ..wind }.sample_wind(point, 1.0),
        Vec2::ZERO
    );
}

#[test]
fn extracted_globals_use_both_environment_samples_and_fall_back_to_virtual_time() {
    let mut world = World::new();
    let origin = [12.0, 0.0, 16.0];
    let wind = WorldWind3d {
        speed: 2.0,
        ..Default::default()
    };
    world.spawn(wind);
    let extracted = ExtractedWind3d::capture(&world).at_time(4.0);
    assert_eq!(
        extracted.globals(origin),
        GlobalShaderParams::new(wind, 4.0, origin)
    );
    assert_eq!(
        extracted.previous_globals(0.5, origin),
        GlobalShaderParams::new(wind, 3.5, origin)
    );

    let mut phase = WindPhase3d::at_time(&wind, 1.0);
    phase.advance(
        &WorldWind3d {
            gust_frequency: 0.5,
            ..wind
        },
        0.25,
    );
    world.insert_resource(phase);
    let extracted = ExtractedWind3d::capture(&world).at_time(4.0);
    assert_eq!(extracted.current().wind_phase, phase);
    assert_eq!(
        extracted.globals(origin).wind_motion[0],
        phase.gust_phase() as f32
    );

    let mut history = EnvironmentHistory3d::new(EnvironmentFrame3d {
        wind,
        ..Default::default()
    });
    let mut next = EnvironmentFrame3d::from_cyclic_phase(2.5);
    next.wind.speed = 8.0;
    history.advance_with(next, 0.25);
    world.insert_resource(history);
    let extracted = ExtractedWind3d::capture(&world).at_time(4.0);
    assert_eq!(
        extracted.globals(origin),
        GlobalShaderParams::from_environment(history.current(), origin)
    );
    assert_eq!(
        extracted.previous_globals(0.5, origin),
        GlobalShaderParams::from_environment(history.previous(), origin)
    );
    // Zero, negative, or non-finite deltas must hold the current environment rather than rewinding.
    for delta in [0.0, -0.5, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert_eq!(
            extracted.previous_globals(delta, origin),
            extracted.globals(origin),
            "delta={delta:?}"
        );
    }
    let stateless = ExtractedWind3d::capture(&{
        let mut w = World::new();
        w.spawn(wind);
        w
    })
    .at_time(4.0);
    for delta in [0.0, -0.5, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert_eq!(
            stateless.previous_globals(delta, origin),
            stateless.globals(origin),
            "stateless delta={delta:?}"
        );
    }
}

#[test]
fn exempt_camera_wind_coordinates_survive_origin_rebases() {
    use crate::ViewTemporalContext;
    use nara_core::{Mat4, Vec3};
    use nara_render_core::{RenderImage2d, RenderTarget};
    let target = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let index = 1;
    let mut temporal = ViewTemporalContext {
        prev_world_to_clip: Mat4::IDENTITY,
        prev_relative_world_to_clip: Mat4::IDENTITY,
        prev_origin: Vec3::ZERO,
        prev_forward: Vec3::NEG_Z,
        world_origin_offset: [0.0; 3],
        time_seconds: 0.0,
        delta_seconds: 0.0,
        frame_index: index,
        reset_geometry: index == 0,
        reset_lighting: index == 0,
        target,
        target_sequence: u64::from(index) + 1,
    };
    let origin = Vec3::new(1.25, 0., -3.5);
    let before = wind_origin(&temporal, origin, true);
    let delta = Vec3::new(1025., 0., -4097.);
    temporal.apply_origin_rebase(delta);
    assert_eq!(wind_origin(&temporal, origin, true), before);
    assert_eq!(wind_origin(&temporal, origin - delta, false), before);
    assert_ne!(wind_origin(&temporal, origin, false), before);
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn public_previous_globals_match_extracted_wind_bits() {
    let (device, _) = wgpu::Device::noop(&Default::default());
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d::default(),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let mut world = World::new();
    let allocation = GpuAllocation::default();
    for with_history in [false, true] {
        if with_history {
            let mut history =
                EnvironmentHistory3d::new(EnvironmentFrame3d::from_cyclic_phase(0.25));
            history.advance_with(EnvironmentFrame3d::from_cyclic_phase(2.5), 0.25);
            world.insert_resource(history);
        }
        let wind = ExtractedWind3d::capture(&world).at_time(16_777_216.125);
        let field = WindField3d {
            params: wind.current().wind,
            authored: with_history,
            time_seconds: wind.time_seconds as f32,
            noise: texture.create_view(&Default::default()),
            noise_residency: allocation.id(),
            wind,
            previous_committed: None,
        };
        let origin = [50_000_000.125, 0., -50_000_000.25];
        assert_eq!(
            bytemuck::bytes_of(&field.previous_globals(0.125, origin)),
            bytemuck::bytes_of(&wind.previous_globals(0.125, origin))
        );
        // When the view has a committed previous environment, `previous_globals` and
        // `previous_view_globals` reproduce it exactly even across zero-delta frames or edits.
        let committed_env = EnvironmentFrame3d::from_cyclic_phase(1.75);
        let committed_origin = [100_000.5, 0., -200_000.25];
        let committed_field = WindField3d {
            previous_committed: Some(CommittedWind {
                environment: committed_env,
                view_origin: committed_origin,
            }),
            ..field
        };
        assert_eq!(
            bytemuck::bytes_of(&committed_field.previous_globals(0.0, origin)),
            bytemuck::bytes_of(&GlobalShaderParams::from_environment(
                &committed_env,
                origin
            ))
        );
        assert_eq!(
            bytemuck::bytes_of(&committed_field.previous_view_globals(0.0, origin)),
            bytemuck::bytes_of(&GlobalShaderParams::from_environment(
                &committed_env,
                committed_origin
            ))
        );
    }
}
