use std::time::Duration;

use nara_app::App;
use nara_camera_rig::{CameraBrain, CameraRigPlugin, VirtualCamera};
use nara_core::Vec3;
use nara_ecs::ChildOf;
use nara_input::InputPlugin;
use nara_render_3d::{Camera, Render3dPlugins};
use nara_render_core::{ExtractedViews, RenderImage2d, RenderTarget, ViewportRect};
use nara_scene::{
    Easing,
    spatial::{GlobalTransform, Transform},
};

#[test]
fn physical_and_virtual_lenses_keep_optics_while_volume_blends_blur() {
    use nara_camera_rig::{AtmosphereVolume, CameraLens};
    use nara_render_core::{
        RenderFrameSourceGeneration, RenderImagePacket, build_image_render_frame_packet,
    };
    use nara_render_data::{AtmosphereSettings, DofVolumeSettings};
    use nara_render_data_3d::{DepthOfFieldSettings, ResolvedAtmosphere};

    let mut app = App::new();
    app.add_plugins(Render3dPlugins).unwrap();
    app.add_plugins((InputPlugin, CameraRigPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    let image = RenderImage2d::allocate_handle().unwrap();
    let viewport = ViewportRect::new(0, 0, 64, 64).unwrap();
    let camera = Camera::pbr_3d()
        .with_target(RenderTarget::Image(image))
        .with_viewport(viewport);
    let physical = CameraLens {
        focus_distance: 7.,
        f_stop: 2.,
        focal_length_mm: 35.,
        ..Default::default()
    };
    let directed = CameraLens {
        focus_distance: 21.,
        f_stop: 8.,
        focal_length_mm: 85.,
        ..Default::default()
    };
    world.spawn((VirtualCamera::pbr_3d(), directed));
    let mut cases = Vec::new();
    for authored in [false, true] {
        let a = world.spawn((camera, physical)).id();
        let b = world.spawn((camera, CameraBrain::default())).id();
        for (eye, lens) in [(a, physical), (b, directed)] {
            if authored {
                world
                    .entity_mut(eye)
                    .insert(DepthOfFieldSettings::default());
            }
            cases.push((eye, lens, authored));
        }
    }
    let volume = world
        .spawn((
            AtmosphereVolume::default(),
            AtmosphereSettings {
                dof: Some(DofVolumeSettings {
                    max_blur_px: 32.,
                    ..Default::default()
                }),
                ..Default::default()
            },
            Transform::IDENTITY,
        ))
        .id();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    for (frame, x, weight) in [(1, 0., 1.), (2, 1.5, 0.5), (3, 3., 0.)] {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(volume)
            .unwrap()
            .translation
            .x = x;
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        let packet = build_image_render_frame_packet(
            source,
            frame,
            world.resource::<ExtractedViews>(),
            RenderImagePacket::new(image, viewport.extent()).unwrap(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(packet.views().len(), cases.len());
        for &(eye, lens, authored) in &cases {
            let view = packet
                .views()
                .iter()
                .find(|v| v.camera_entity == eye)
                .unwrap();
            let dof = packet
                .view_override::<ResolvedAtmosphere>(view.id)
                .unwrap()
                .dof;
            let baseline = world.get::<DepthOfFieldSettings>(eye);
            assert_eq!(baseline.map(|v| v.max_blur_px), authored.then_some(16.));
            if !authored && weight == 0. {
                assert_eq!(dof, None);
                continue;
            }
            let base = if authored { 16. } else { 0. };
            assert_eq!(
                dof,
                Some(DepthOfFieldSettings {
                    enabled: true,
                    focus_distance: lens.focus_distance,
                    aperture_f_stop: lens.f_stop,
                    focal_length_mm: lens.focal_length_mm,
                    max_blur_px: base + weight * (32. - base),
                    ..Default::default()
                })
            );
        }
    }
}

#[test]
fn directed_camera_rotation_preserves_world_space_celestial_lighting() {
    use nara_core::Quat;
    use nara_render_3d::{DayNightCycle3d, DayNightMoonLight, DayNightSunLight};
    use nara_render_data::RenderLayers;
    use nara_render_data_3d::{ShadowConfig3d, light_extraction::SceneLights};

    for sun in [true, false] {
        let mut app = App::new();
        app.add_plugins(Render3dPlugins).unwrap();
        app.add_plugins((InputPlugin, CameraRigPlugin)).unwrap();
        let cycle = DayNightCycle3d {
            paused: true,
            time_of_day_hours: if sun { 9.0 } else { 0.0 },
            lunar_day: 29.53059 * 0.5,
            ..Default::default()
        };
        let sample = cycle.evaluate();
        let expected = if sun {
            sample.sun_direction
        } else {
            sample.moon_direction
        };
        let world = app.world_mut().unwrap();
        world.spawn(cycle);
        let camera = world
            .spawn((
                Camera::pbr_3d(),
                CameraBrain::default().with_default_blend(0.0, Easing::Linear),
                Transform::from_xyz(100.0, 0.0, 0.0),
            ))
            .id();
        let director = world
            .spawn((
                VirtualCamera {
                    kind: nara_camera_rig::ShotKind::Pbr3d,
                    ..Default::default()
                },
                Transform {
                    translation: Vec3::X * 20.0,
                    rotation: Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
                    ..Default::default()
                },
            ))
            .id();
        let light = world.spawn(ChildOf(camera)).id();
        if sun {
            world.entity_mut(light).insert(DayNightSunLight);
        } else {
            world.entity_mut(light).insert(DayNightMoonLight);
        }
        let mut lights = SceneLights::default();
        for enabled in [true, false] {
            app.world_mut()
                .unwrap()
                .get_mut::<VirtualCamera>(director)
                .unwrap()
                .enabled = enabled;
            app.update_with_delta(Duration::ZERO).unwrap();
            lights.capture(
                app.world(),
                ShadowConfig3d::default(),
                |_| {},
                |_, _| [0; 4],
            );
            let captured = lights.for_layers(RenderLayers::default());
            assert_eq!(captured.directional_count(), 1);
            assert!(captured.sun_direction().abs_diff_eq(expected, 1.0e-5));
            assert!(
                app.world()
                    .get::<GlobalTransform>(light)
                    .unwrap()
                    .forward()
                    .abs_diff_eq(-expected, 1.0e-5)
            );
        }
    }
}
