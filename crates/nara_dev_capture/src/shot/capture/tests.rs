use crate::shot::{Options, camera, wire::CaptureCameraPose};
use nara_app::{CoreStage, Plugin};
use nara_dev_protocol::visual_verification::{CameraTarget, CaptureSettings};
use nara_ecs::World;
use nara_render_core::{
    Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
};
use nara_render_host::offscreen::OffscreenFrame;
use nara_scene::{
    Name,
    components::{CameraSource, ParticleEmitter3dSource, Trail3dSource},
    cooked::UnknownComponentPolicy,
    spatial::{GlobalTransform, Transform},
};
use nara_vfx_3d::GpuParticleEmitter3d;
use std::{path::Path, time::Duration};

use super::setup::{
    bind_preview_cameras, check_skipped_camera_component, component_hash, validate_scene_budget,
};
use super::*;
use nara_animation::{BoneSocket, BoneSocketTarget};
use nara_camera_rig::{CameraBrain, VirtualCamera};
use nara_core::{Quat, Vec3};
use nara_gi_3d::Gi3dPlugin;

#[test]
fn missing_camera_registration_is_fatal_but_unknown_game_data_can_skip() {
    for id in [
        "nara.Fog3dSource",
        "nara.MotionBlurSettings",
        "nara.SsrSettings",
        "nara.AutoExposure3d",
        "nara.OutlineSettings3d",
    ] {
        assert!(
            matches!(check_skipped_camera_component(component_hash(id)),Err(CaptureError::InvalidCamera(message)) if message.contains(id))
        );
    }
    check_skipped_camera_component(component_hash("game.Health")).unwrap();

    // Deliberately omit all registrations and inspect the actual skipped wire column.
    use nara_reflect::ComponentSchemaCatalog;
    use nara_scene::{
        authoring::{SceneDocument, SceneEntity},
        components::Fog3dSource,
        cook::cook_flattened_scene,
        cooked::{CookedRegistry, CookedScene},
    };
    let mut scene = SceneDocument::new("0193f300-657f-7000-8000-000000000001".parse().unwrap());
    let mut camera = SceneEntity::new(
        "0193f300-657f-7000-8000-000000000002".parse().unwrap(),
        "Fog",
    );
    camera.set(&Fog3dSource::default()).unwrap();
    scene.entities.push(camera);
    let mut schemas = nara_render_data::builtin_render_data_schemas().unwrap();
    schemas.extend(nara_render_data_3d::builtin_render_data_3d_schemas().unwrap());
    let catalog = ComponentSchemaCatalog::from_components(schemas).unwrap();
    let cooked = cook_flattened_scene(&scene, &catalog).unwrap();
    let parsed = CookedScene::parse(&cooked.bytes).unwrap();
    let prepared = parsed
        .prepare_with_policy(&CookedRegistry::new(), UnknownComponentPolicy::Skip)
        .unwrap();
    // Cooking can add required spatial columns alongside fog.
    let missing = prepared
        .skipped_components()
        .iter()
        .find(|column| column.type_hash == component_hash("nara.Fog3dSource"))
        .expect("expected the unregistered fog column");
    assert_eq!(missing.row_count, 1);
    assert!(matches!(
        check_skipped_camera_component(missing.type_hash),
        Err(CaptureError::InvalidCamera(_))
    ));
}
#[test]
fn preview_app_installs_world_3d_and_gi_without_plugin_conflicts() {
    let mut app = preview_app(&[], Duration::from_millis(16)).unwrap();
    use nara_ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings};
    app.set_schedule_build_settings(
        CoreStage::Extract,
        ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        },
    )
    .unwrap();
    let report = app.inspect_schedule(CoreStage::Extract).unwrap();
    assert!(report.ambiguities.is_empty(), "{:?}", report.ambiguities);
    assert!(app.has_plugin(nara_world_3d::WORLD_3D_SIMULATION_PLUGIN_ID));
    assert!(app.has_plugin(nara_world_3d::WORLD_3D_RENDER_PLUGIN_ID));
    assert!(app.has_plugin(Gi3dPlugin::declaration().id));
    assert!(app.has_plugin(nara_post_process_3d::POST_PROCESS_3D_PLUGIN_ID));
    assert!(app.has_plugin(nara_sprite_3d::SPRITE_3D_SIMULATION_PLUGIN_ID));
    assert!(app.has_plugin(nara_sprite_3d::SPRITE_3D_RENDER_PLUGIN_ID));
    assert!(
        app.world()
            .contains_resource::<nara_render_data_3d::Sprite3dPickSnapshot>()
    );
    assert!(
        app.world()
            .resource::<nara_asset::AssetServer>()
            .loader_registry()
            .contains::<nara_asset::Heightfield3dAsset>()
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        !app.world()
            .contains_resource::<nara_render_core::gpu::ray_tracing::ActiveRtScene>()
    );
}

#[test]
fn flat_metadata_preserves_parent_shear_and_virtual_lens() {
    use nara_render_data::{Camera, CameraProjection};
    use nara_scene::spatial::ChildOf;
    let settings = CaptureSettings::default();
    let extent = Extent2d::new(settings.width, settings.height).unwrap();
    let images =
        [RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap()];
    let mut app = preview_app(&images, Duration::from_millis(16)).unwrap();
    let world = app.world_mut().unwrap();
    let parent = world
        .spawn(Transform {
            scale: Vec3::new(1., 2., 1.),
            ..Default::default()
        })
        .id();
    let projection = CameraProjection::Orthographic {
        height: 100.,
        zoom: 1.,
        near: 0.1,
        far: 1000.,
    };
    let physical = world
        .spawn((
            Camera {
                projection,
                ..Camera::flat_2d()
            },
            ChildOf(parent),
            Transform::from_xyz(1., 2., 0.).with_rotation(Quat::from_rotation_z(0.5)),
        ))
        .id();
    bind_preview_cameras(&mut app, &images, &settings).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let (origin, x, y, _) = world
        .get::<GlobalTransform>(physical)
        .unwrap()
        .affine_2d_axes();
    assert!(x.dot(y).abs() > 0.1);
    let view = world.resource::<ExtractedViews>().as_slice()[0];
    let (pose, height, zoom) = view.mapping_2d().unwrap().camera();
    assert_eq!((height, zoom), (100., 1.));
    assert_eq!(
        pose,
        nara_core::Mat3::from_cols(x.extend(0.), y.extend(0.), origin.extend(1.))
    );
    world.entity_mut(physical).insert(CameraBrain::default());
    world.spawn(VirtualCamera {
        height: Some(80.),
        zoom: Some(4.),
        ..Default::default()
    });
    app.update_with_delta(Duration::ZERO).unwrap();
    let view = app.world().resource::<ExtractedViews>().as_slice()[0];
    let (_, height, zoom) = view.mapping_2d().unwrap().camera();
    assert_eq!((height, zoom), (20., 4.));
}
#[test]
fn capture_build_isolates_unselected_viewports_and_canvas_requests() {
    use nara_core::Vec2;
    use nara_dev_protocol::visual_verification::CameraOverride;
    use nara_render_core::{PixelArtPreset2d, ViewportRect};
    use nara_render_data::{Camera, CameraPipeline};
    for camera in [
        None,
        Some(CameraOverride::TwoD {
            center: Vec2::ZERO,
            zoom: 2.,
        }),
        Some(CameraOverride::ThreeD {
            eye: Vec3::Z,
            target: Vec3::ZERO,
            fov_deg: 60.,
        }),
    ] {
        let mut settings = CaptureSettings::default();
        settings.camera = camera;
        settings.width = 320;
        settings.height = 180;
        let extent = Extent2d::new(settings.width, settings.height).unwrap();
        let images =
            [RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap()];
        let mut app = preview_app(&images, Duration::from_millis(16)).unwrap();
        for order in 0..3 {
            let mut cam = Camera::flat_2d();
            cam.order = order;
            cam.viewport = ViewportRect::new(0, 0, 64, 64);
            if let CameraPipeline::Flat2d(config) = &mut cam.pipeline {
                config.pixel_art =
                    Some(PixelArtPreset2d::default().with_nearest_sampling(order == 1));
            }
            app.world_mut().unwrap().spawn(cam);
        }
        bind_preview_cameras(&mut app, &images, &settings).unwrap();
        for index in 1..=2 {
            app.update_with_delta(Duration::ZERO).unwrap();
            check_routes(&app).unwrap();
            let views = app.world().resource::<ExtractedViews>();
            assert_eq!(views.len(), 1);
            OffscreenFrame::capture(
                views,
                index,
                RenderFrameSourceGeneration::try_acquire().unwrap(),
            )
            .unwrap();
        }
    }
}

#[test]
fn preview_extracts_virtual_camera_pose_from_bone_socket() {
    let mut settings = CaptureSettings::default();
    settings.cameras.push(CameraTarget::Name("Capture".into()));
    let extent = Extent2d::new(settings.width, settings.height).unwrap();
    let images =
        [RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap()];
    let mut app = preview_app(&images, Duration::from_millis(16)).unwrap();
    let world = app.world_mut().unwrap();
    let physical_eye = Vec3::new(0.0, 0.0, 10.0);
    let physical_camera = world
        .spawn((
            Name("Capture".into()),
            CameraSource {
                enabled: false,
                ..CameraSource::pbr_3d()
            },
            CameraBrain::default(),
            Transform::from_translation(physical_eye),
        ))
        .id();
    let bone = world
        .spawn(
            Transform::from_translation(Vec3::new(3.0, 2.0, 1.0))
                .with_rotation(Quat::from_rotation_y(std::f32::consts::FRAC_PI_2)),
        )
        .id();
    let shot = world
        .spawn((
            VirtualCamera {
                projection: Some(nara_render_3d::CameraProjection::Orthographic {
                    height: 6.,
                    zoom: 2.,
                    near: 0.25,
                    far: 50.,
                }),
                ..VirtualCamera::pbr_3d()
            },
            BoneSocket {
                local_offset: Transform::from_translation(2.0 * Vec3::X),
                ..BoneSocket::new(BoneSocketTarget::Entity(bone.into()))
            },
        ))
        .id();

    let bindings = bind_preview_cameras(&mut app, &images, &settings).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world();
    let expected_eye = Vec3::new(3.0, 2.0, -1.0);
    let socket_pose = world.get::<GlobalTransform>(shot).unwrap();
    assert!(socket_pose.translation().abs_diff_eq(expected_eye, 1e-5));
    assert!(
        world
            .get::<GlobalTransform>(physical_camera)
            .unwrap()
            .translation()
            .abs_diff_eq(physical_eye, 1e-5)
    );
    let presentation = world.resource::<nara_render_data::CameraPresentationPoses>();
    assert!(
        Vec3::from(presentation.get(physical_camera).unwrap().translation)
            .abs_diff_eq(expected_eye, 1e-5)
    );
    let view = world
        .resource::<ExtractedViews>()
        .as_slice()
        .iter()
        .find(|view| view.target == bindings[0].target)
        .unwrap();
    assert_eq!(view.camera_entity, physical_camera);
    let view = *view;
    let frozen = camera::PbrShot::freeze(world, &view).unwrap();
    app.world_mut()
        .unwrap()
        .entity_mut(physical_camera)
        .remove::<nara_render_3d::Camera>();
    let CaptureCameraPose::ThreeD {
        eye,
        forward,
        projection,
        ..
    } = camera::describe(app.world(), &view, Some(&frozen), bindings[0].override_pose)
        .unwrap()
        .pose
    else {
        panic!("expected a 3D capture view");
    };
    assert!(matches!(
        projection,
        crate::shot::wire::CaptureProjection::Orthographic {
            viewport_height: 3.,
            near: 0.25,
            far: 50.
        }
    ));
    assert!(Vec3::from_array(eye).abs_diff_eq(expected_eye, 1e-5));
    assert!(Vec3::from_array(forward).abs_diff_eq(Vec3::NEG_X, 1e-5));
}

#[test]
fn scene_budget_counts_all_emitters_and_trails_before_hydration() {
    let mut world = World::new();
    for _ in 0..61 {
        world.spawn(ParticleEmitter3dSource {
            max_particles: 4096,
            ..Default::default()
        });
    }
    assert!(validate_scene_budget(&mut world).is_ok());
    let extra = world
        .spawn(ParticleEmitter3dSource {
            max_particles: 4096,
            ..Default::default()
        })
        .id();
    assert_eq!(
        validate_scene_budget(&mut world).unwrap_err().code(),
        "nara.shot.scene_budget_exceeded"
    );
    world.despawn(extra);
    for _ in 0..391 {
        world.spawn(Trail3dSource {
            max_points: 256,
            ..Default::default()
        });
    }
    assert!(
        validate_scene_budget(&mut world)
            .unwrap_err()
            .to_string()
            .contains("trail capacity")
    );
}

#[test]
fn scene_budget_rejects_gpu_emitters_above_particle_limit() {
    let mut world = World::new();
    let emitter = GpuParticleEmitter3d {
        max_particles: u32::MAX,
        ..Default::default()
    };
    world.spawn(emitter);
    assert!(validate_scene_budget(&mut world).is_ok());
    world.spawn(emitter);
    assert_eq!(
        validate_scene_budget(&mut world).unwrap_err().code(),
        "nara.shot.scene_budget_exceeded"
    );
}

#[test]
fn scene_budget_shares_particle_limit_between_cpu_and_gpu_emitters() {
    let mut world = World::new();
    for max_particles in [125_000, 124_000] {
        world.spawn(GpuParticleEmitter3d {
            max_particles,
            ..Default::default()
        });
    }
    let cpu = world
        .spawn(ParticleEmitter3dSource {
            max_particles: 1_000,
            ..Default::default()
        })
        .id();
    assert!(validate_scene_budget(&mut world).is_ok());
    world
        .get_mut::<ParticleEmitter3dSource>(cpu)
        .unwrap()
        .max_particles += 1;
    assert_eq!(
        validate_scene_budget(&mut world).unwrap_err().code(),
        "nara.shot.scene_budget_exceeded"
    );
}

#[test]
fn scene_budget_rejects_invalid_emission_and_lifetime() {
    for (rate, lifetime) in [
        (f32::INFINITY, 1.0),
        (1.0, f32::NAN),
        (-1.0, 1.0),
        (1.0, -1.0),
    ] {
        let mut world = World::new();
        world.spawn(ParticleEmitter3dSource {
            rate,
            lifetime,
            ..Default::default()
        });
        assert_eq!(
            validate_scene_budget(&mut world).unwrap_err().code(),
            "nara.shot.scene_budget_exceeded"
        );
    }
}

#[test]
fn public_shot_entry_points_classify_invalid_request_consistently() {
    let mut settings = crate::shot::wire::CaptureSettings::default();
    settings.width = 0;
    let options = Options {
        archive: std::path::PathBuf::from("missing.npak"),
        scene: None,
        settings,
    };
    let out = Path::new("out.png");
    for err in [
        run(&options, out).unwrap_err(),
        load_preview(&options)
            .err()
            .expect("invalid width must fail"),
        crate::shot::budget::run(&options)
            .err()
            .expect("invalid width must fail"),
    ] {
        assert!(matches!(err, CaptureError::InvalidRequest(_)));
        assert_eq!(err.code(), "nara.shot.invalid_arguments");
        assert_eq!(err.exit_code(), 2);
    }
}
