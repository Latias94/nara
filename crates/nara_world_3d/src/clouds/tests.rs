use super::*;
use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
use nara_core::{Mat4, ViewMapping3d};
use nara_render_core::gpu::ViewTemporalContext;
use nara_render_data::{CloudWeatherMap3d, HeroCloudVolume3d};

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
        submission_sequence: sequence,
    }
}

fn stage(
    feature: &mut VolumetricCloudsFeature3d,
    frame: &RenderFramePacket,
    sequence: u64,
) -> bool {
    let view = &frame.views()[0];
    let temporal = temporal(frame, sequence);
    let identity = feature.authored.identity(view.id, feature.origin);
    let matches = feature.history.previous(frame, view, temporal) == Some(&identity);
    feature.history.stage(frame, view, temporal, identity);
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
    let a = crate::gpu::test_frame([(world.spawn_empty().id(), mapping)]);
    let b = crate::gpu::test_frame([(world.spawn_empty().id(), mapping)]);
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
            assert!(cloud.history.submitted(frame.views()[0].id) == Some(&old));
        }
    }
    let new_weather = cloud.authored.identity(a.views()[0].id, cloud.origin);

    world.spawn((HeroCloudVolume3d::default(), GlobalTransform3d::IDENTITY));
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
    assert!(cloud.history.submitted(a.views()[0].id) == Some(&new));
    assert!(cloud.history.submitted(b.views()[0].id) == Some(&old));

    cloud.begin_frame_extraction(&world, &views, true);
    cloud.extract(&world, &views);
    assert!(stage(&mut cloud, &a, 3));
    assert!(!stage(&mut cloud, &b, 3));
    cloud.finish_frame_extraction(true);
    cloud.finish_target(&a, true);
    cloud.finish_target(&b, true);
    assert!(cloud.history.submitted(b.views()[0].id) == Some(&new));
}
