use super::*;
use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
use nara_core::{Mat4, ViewMapping3d};
use nara_render_core::gpu::ViewTemporalContext;
use nara_render_data_3d::{CloudWeatherMap3d, HeroCloudVolume3d};

fn temporal(frame: &RenderFramePacket, sequence: u64) -> ViewTemporalContext {
    ViewTemporalContext {
        prev_world_to_clip: Mat4::IDENTITY,
        prev_relative_world_to_clip: Mat4::IDENTITY,
        prev_origin: Vec3::ZERO,
        prev_forward: Vec3::NEG_Z,
        world_origin_offset: [0.0; 3],
        time_seconds: 0.0,
        delta_seconds: 0.0,
        frame_index: 0,
        reset_geometry: false,
        reset_lighting: false,
        target: frame.temporal_target(),
        target_sequence: sequence,
    }
}

fn stage(
    feature: &mut VolumetricCloudsFeature3d,
    frame: &RenderFramePacket,
    sequence: u64,
) -> bool {
    let view = &frame.views()[0];
    let temporal = temporal(frame, sequence);
    let sample = CloudSample {
        aerial: Default::default(),
        identity: feature.authored.identity(view.id, feature.origin),
        advection: [1.0e10 + sequence as f64 * 0.125, 0.],
    };
    let offset = feature
        .history
        .previous(frame, view, temporal)
        .and_then(|prev| sample.displacement_since(prev));
    if let Some(offset) = offset {
        assert_eq!(offset, Vec2::new(0.125, 0.0));
    }
    let matches = offset.is_some();
    feature.history.stage(frame, view, temporal, sample);
    matches
}

#[test]
fn rejected_cloud_identity_retries_and_each_target_commits_its_own_history() {
    let mut world = World::new();
    world.spawn(VolumetricClouds3d::default());
    let rgba = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; 4],
    )
    .unwrap();
    let weather = world
        .spawn(CloudWeatherMap3d {
            image: Some(rgba.into()),
            ..Default::default()
        })
        .id();
    let mapping = ViewMapping3d::new(Mat4::IDENTITY).unwrap();
    let camera = world.spawn_empty().id();
    let a = crate::gpu::test_frame(&world, [(camera, mapping)]);
    let camera = world.spawn_empty().id();
    let b = crate::gpu::test_frame(&world, [(camera, mapping)]);
    let views = [&a, &b];
    let mut cloud = VolumetricCloudsFeature3d::default();

    cloud.begin_frame_extraction(&world, &views, true);
    cloud.extract(&world, &views);
    let old = cloud.authored.identity(a.views()[0].id, cloud.origin);
    for frame in views {
        assert!(!stage(&mut cloud, frame, 1));
    }
    cloud.finish_frame_extraction(true);
    for frame in views {
        cloud.finish_target(frame, true);
    }

    world.get_mut::<CloudWeatherMap3d>(weather).unwrap().blend = 0.25;
    for _ in 0..2 {
        cloud.begin_frame_extraction(&world, &views, true);
        cloud.extract(&world, &views);
        assert!(old != cloud.authored.identity(a.views()[0].id, cloud.origin));
        for frame in views {
            assert!(!stage(&mut cloud, frame, 2));
        }
        cloud.finish_frame_extraction(false);
        for frame in views {
            assert!(
                cloud
                    .history
                    .submitted(frame.views()[0].id)
                    .map(|s| &s.identity)
                    == Some(&old)
            );
        }
    }
    let new_weather = cloud.authored.identity(a.views()[0].id, cloud.origin);

    world.spawn((HeroCloudVolume3d::default(), GlobalTransform::IDENTITY));
    cloud.begin_frame_extraction(&world, &views, true);
    cloud.extract(&world, &views);
    let new = cloud.authored.identity(a.views()[0].id, cloud.origin);
    assert!(new != new_weather);
    for frame in views {
        assert!(!stage(&mut cloud, frame, 2));
    }
    cloud.finish_target(&b, false);
    cloud.finish_frame_extraction(true);
    cloud.finish_target(&a, true);
    assert!(
        cloud
            .history
            .submitted(a.views()[0].id)
            .map(|s| &s.identity)
            == Some(&new)
    );
    assert!(
        cloud
            .history
            .submitted(b.views()[0].id)
            .map(|s| &s.identity)
            == Some(&old)
    );

    cloud.begin_frame_extraction(&world, &views, true);
    cloud.extract(&world, &views);
    assert!(stage(&mut cloud, &a, 3));
    assert!(!stage(&mut cloud, &b, 3));
    cloud.finish_frame_extraction(true);
    cloud.finish_target(&a, true);
    cloud.finish_target(&b, true);
    assert!(
        cloud
            .history
            .submitted(b.views()[0].id)
            .map(|s| &s.identity)
            == Some(&new)
    );
}

#[test]
fn cloud_reflections_have_no_march_or_history_scratch() {
    let mut world = World::new();
    world.spawn(VolumetricClouds3d::default());
    let main = world.spawn_empty().id();
    let mirror = world.spawn(crate::PlanarReflectionGuard).id();
    let mapping = ViewMapping3d::new(Mat4::IDENTITY).unwrap();
    let frame = crate::gpu::test_frame(&world, [(main, mapping), (mirror, mapping)]);
    let mut clouds = VolumetricCloudsFeature3d::default();
    clouds.extract(&world, &[&frame]);
    for view in frame.views() {
        assert_eq!(clouds.is_active_for_view(view), view.camera_entity == main);
        assert_eq!(
            clouds.scratch_texture(view).is_some(),
            view.camera_entity == main
        );
    }
}

#[test]
fn cloud_tiles_bound_eight_towers_and_preserve_near_plane_crossings() {
    let mut hero = HeroUniform::zeroed();
    hero.radii_billow = [0.05, 0.05, 0.05, 0.];
    let tiles = hero_tiles(&[hero; 8], Mat4::IDENTITY, 1600, 900);
    assert_eq!(
        tiles.iter().flatten().filter(|&&mask| mask == 255).count(),
        4
    );
    assert_eq!(
        tiles.iter().flatten().filter(|&&mask| mask == 0).count(),
        124
    );
    let mut projection = Mat4::IDENTITY;
    projection.z_axis.w = -1.;
    projection.w_axis.w = 0.;
    assert_eq!(hero_tiles(&[hero], projection, 1600, 900), [[1; 4]; 32]);
    hero.center_density[2] = 2.;
    assert_eq!(hero_tiles(&[hero], projection, 1600, 900), [[0; 4]; 32]);
}

#[test]
fn cloud_compact_dispatch_covers_odd_edges_and_rotates_four_phases() {
    for (width, height, marches) in [
        (800, 450, 90_000),
        (400, 225, 22_600),
        (1, 1, 1),
        (31, 19, 160),
    ] {
        let compact = crate::gpu::compact_extent(Extent2d { width, height });
        assert_eq!(compact.width * compact.height, marches);
        let mut covered = vec![0; (width * height) as usize];
        for phase in 0..4 {
            for y in 0..compact.height {
                for x in 0..compact.width {
                    let px = (2 * x + (phase & 1)).min(width - 1);
                    let py = (2 * y + (phase >> 1)).min(height - 1);
                    covered[(py * width + px) as usize] += 1;
                }
            }
        }
        assert!(covered.iter().all(|&n| n >= 1));
        if width % 2 == 0 && height % 2 == 0 {
            assert!(covered.iter().all(|&n| n == 1));
        }
    }
}

#[test]
fn retirement_matches_only_the_current_cloud_presentation() {
    let mut world = World::new();
    let mut clouds = VolumetricCloudsFeature3d::default();
    let mapping = ViewMapping3d::new(Mat4::IDENTITY).unwrap();
    let frames = [0, 1].map(|_| {
        let camera = world.spawn_empty().id();
        let frame = crate::gpu::test_frame(&world, [(camera, mapping)]);
        stage(&mut clouds, &frame, 1);
        clouds.finish_target(&frame, true);
        frame
    });
    let [a, b] = &frames;
    clouds.retire_targets(&|target, stamp| {
        target == a.temporal_target() && stamp != a.presentation_stamp()
    });
    assert!(clouds.history.submitted(a.views()[0].id).is_some());
    clouds.retire_targets(&|target, stamp| {
        target == a.temporal_target() && stamp == a.presentation_stamp()
    });
    assert!(clouds.history.submitted(a.views()[0].id).is_none());
    assert!(clouds.history.submitted(b.views()[0].id).is_some());
}

#[test]
fn exempt_camera_skips_large_world_translation_on_every_axis() {
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let frame = crate::gpu::test_frame(
        &world,
        [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
    );
    let view = &frame.views()[0];
    let origin = WorldOriginOffset3d {
        accumulated_offset: [1e10, 128., -1e10],
        ..Default::default()
    };
    let point = Vec3::new(0.125, 2., -0.5);
    assert_eq!(
        crate::gpu::camera_origin(&world, view, origin).local_to_world_f64(point),
        [1e10 + 0.125, 130., -1e10 - 0.5]
    );
    world
        .entity_mut(camera)
        .insert(nara_scene::spatial::OriginExempt);
    assert_eq!(
        crate::gpu::camera_origin(&world, view, origin).local_to_world_f64(point),
        point.as_dvec3().to_array()
    );
}

#[test]
fn cloud_and_godray_demand_tracks_compute_and_storage_texture_count() {
    use nara_render_core::gpu::{GpuCapabilitiesSummary, GpuFeatureTier};
    let mut world = World::new();
    world.spawn(VolumetricClouds3d {
        enabled: true,
        density: 1.,
        coverage: 1.,
        ..Default::default()
    });
    world.spawn(nara_render_3d::DirectionalLight {
        shadows_enabled: true,
        intensity: 1.,
        ..Default::default()
    });
    let camera = world.spawn(crate::VolumetricGodrays3d::default()).id();
    let frame = crate::gpu::test_frame(
        &world,
        [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
    );
    let mut clouds = VolumetricCloudsFeature3d::default();
    let mut rays = crate::VolumetricGodraysFeature3d::default();
    for (compute, storage) in [(true, 2), (false, 2), (true, 0), (true, 1), (true, 2)] {
        let caps = GpuCapabilitiesSummary {
            tier: if compute {
                GpuFeatureTier::FullCompute
            } else {
                GpuFeatureTier::DownlevelNoCompute
            },
            compute_shaders: compute,
            storage_buffers: true,
            storage_textures: storage > 0,
            max_storage_textures_per_shader_stage: storage,
            msaa_4x: false,
            timestamp_queries: false,
            material_submission: Default::default(),
        };
        let view = &frame.views()[0];
        for feature in [&mut clouds as &mut dyn RenderFeature3d, &mut rays] {
            feature.prepare_device(caps, wgpu::Backend::Vulkan);
            feature.extract(&world, &[&frame]);
            assert_eq!(feature.is_active_for_view(view), compute && storage >= 2);
            assert_eq!(
                feature.scratch_texture(view).is_some(),
                compute && storage >= 2
            );
        }
    }
}
