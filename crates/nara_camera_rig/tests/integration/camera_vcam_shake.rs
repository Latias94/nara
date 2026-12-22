use std::{f32::consts::PI, time::Duration};

use nara_animation::{
    AnimationPlugin, Easing,
    timeline::{
        CameraCutMarker, TimelineAsset, TimelineBindings, TimelinePlayer, TimelinePlugin,
        TimelineTarget, TimelineTrack,
    },
};
use nara_animation::{BoneSocket, BoneSocketTarget, PosePostProcessPlugin};
use nara_app::{App, CoreStage, FixedUpdateSet, RuntimeTimeSettings};
use nara_asset::{AssetPlugin, add_asset};
use nara_camera_rig::CameraShot;
use nara_camera_rig::{
    CameraBrain, CameraPresentationPoses, CameraRigPlugin, CameraShake, CameraShakeState,
    VirtualCamera,
};
use nara_core::{Mat4, Quat, Vec2, Vec3};
use nara_ecs::{Component, Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource, With};
use nara_input::InputPlugin;
use nara_render_data::Camera;
use nara_render_data::CameraProjection;
use nara_render_frame::{
    ExtractedViews, RenderImage2d, RenderPlugin, RenderTarget, ViewMapping3d, ViewportRect,
};
use nara_scene::{
    FloatingOrigin3d, Name, WorldOriginOffset3d,
    spatial::{ChildOf, GlobalTransform, SpatialPlugin, SpatialSet, Transform, Visibility},
};

mod audit_regressions;

const VIEWPORT: ViewportRect = ViewportRect {
    physical_x: 0,
    physical_y: 0,
    physical_width: 100,
    physical_height: 100,
};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        InputPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        #[cfg(feature = "2d")]
        nara_render_2d::FlatViewPlugin,
        CameraRigPlugin,
    ))
    .unwrap();
    app
}

fn advance(app: &mut App, millis: u64) {
    app.update_with_delta(Duration::from_millis(millis))
        .unwrap();
}

fn camera() -> Camera {
    Camera {
        viewport: Some(VIEWPORT),
        ..Camera::pbr_3d().with_target(RenderTarget::Image(
            RenderImage2d::allocate_handle().unwrap(),
        ))
    }
}

fn mapping(app: &App, entity: Entity) -> ViewMapping3d {
    app.world()
        .resource::<ExtractedViews>()
        .as_slice()
        .iter()
        .find(|view| view.camera_entity == entity)
        .unwrap()
        .mapping_3d()
        .unwrap()
}

fn brain(app: &App, entity: Entity) -> &CameraBrain {
    app.world().get::<CameraBrain>(entity).unwrap()
}

fn presentation(app: &App, entity: Entity) -> Option<nara_core::Affine3A> {
    app.world()
        .resource::<CameraPresentationPoses>()
        .get(entity)
}

#[test]
fn explicit_3d_transition_exposes_timing_and_can_cut_mid_blend() {
    use nara_camera_rig::CameraTransition;

    let mut app = app();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((
            camera(),
            CameraBrain::default().with_default_blend(2.0, Easing::Linear),
        ))
        .id();
    let lens = perspective(0.8, 0.25, 20.0);
    spawn_shot(&mut app, 0, 2.0, 0.0, lens);
    advance(&mut app, 0);
    let blended = spawn_shot(&mut app, 1, 10.0, 0.0, lens);
    app.world_mut()
        .unwrap()
        .get_mut::<VirtualCamera>(blended)
        .unwrap()
        .transition = CameraTransition::Blend {
        duration: 0.5,
        easing: Easing::Linear,
    };
    advance(&mut app, 0);
    advance(&mut app, 125);
    let blend = brain(&app, camera).transition().unwrap();
    assert_eq!(blend.duration, 0.5);
    assert_eq!(blend.elapsed, 0.125);
    assert_eq!(
        Vec3::from(blend.from.pose.pbr().unwrap().translation),
        Vec3::X * 2.0
    );
    let cut = spawn_shot(&mut app, 2, 20.0, 0.0, lens);
    app.world_mut()
        .unwrap()
        .get_mut::<VirtualCamera>(cut)
        .unwrap()
        .transition = CameraTransition::Cut;
    advance(&mut app, 0);
    assert_eq!(brain(&app, camera).active(), Some(cut));
    assert!(brain(&app, camera).transition().is_none());
    assert_eq!(
        Vec3::from(
            brain(&app, camera)
                .current_shot()
                .unwrap()
                .pose
                .pbr()
                .unwrap()
                .translation
        ),
        Vec3::X * 20.0
    );
}

fn perspective(fov_y: f32, near: f32, far: f32) -> CameraProjection {
    CameraProjection::Perspective {
        fov_y,
        near,
        far: Some(far),
    }
}

fn orthographic(viewport_height: f32, near: f32, far: f32) -> CameraProjection {
    CameraProjection::Orthographic {
        height: viewport_height,
        zoom: 1.,
        near,
        far,
    }
}

fn spawn_shot(
    app: &mut App,
    priority: i32,
    position: f32,
    yaw: f32,
    projection: CameraProjection,
) -> Entity {
    app.world_mut()
        .unwrap()
        .spawn((
            VirtualCamera {
                priority,
                projection: Some(projection),
                ..VirtualCamera::pbr_3d()
            },
            Transform::from_translation(Vec3::X * position)
                .with_rotation(Quat::from_rotation_y(yaw)),
        ))
        .id()
}

fn assert_mapping(actual: ViewMapping3d, pose: Mat4, projection: CameraProjection) {
    let expected = projection.view_mapping(pose, VIEWPORT).unwrap();
    assert!(
        actual
            .world_to_clip_matrix()
            .abs_diff_eq(expected.world_to_clip_matrix(), 2e-5)
    );
}

#[test]
fn directed_views_keep_the_canonical_pose_under_a_scaled_parent() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let parent = world
        .spawn(Transform::IDENTITY.with_scale(Vec3::new(2.0, 1.0, 0.5)))
        .id();
    let camera = world
        .spawn((camera(), CameraBrain::default(), ChildOf(parent)))
        .id();
    let lens = perspective(0.9, 0.1, 100.0);
    spawn_shot(&mut app, 0, 0.0, 0.0, lens);
    advance(&mut app, 0);
    spawn_shot(&mut app, 1, 16.0, 0.8, lens);
    advance(&mut app, 0);
    advance(&mut app, 100);
    let shot = brain(&app, camera).current_shot().unwrap();
    let global = app.world().get::<GlobalTransform>(camera).unwrap();
    assert!(brain(&app, camera).blend_progress() < 1.0);
    assert_eq!(
        global.affine(),
        Transform::from_scale(Vec3::new(2.0, 1.0, 0.5)).affine()
    );
    assert_eq!(presentation(&app, camera), Some(shot.pose.pbr().unwrap()));
    assert_mapping(
        mapping(&app, camera),
        shot.pose.pbr().unwrap().into(),
        shot.projection,
    );
}

#[test]
fn directed_children_use_the_published_parent_pose_through_disabled_relays() {
    use nara_ecs::Disabled;

    let mut app = app();
    let world = app.world_mut().unwrap();
    let parent = world.spawn((camera(), CameraBrain::new(0))).id();
    let relay = world.spawn((Disabled, ChildOf(parent))).id();
    let offset = world
        .spawn((
            Disabled,
            Transform::from_xyz(100.0, 0.0, 0.0),
            ChildOf(relay),
        ))
        .id();
    let child = world
        .spawn((camera(), CameraBrain::new(1), ChildOf(offset)))
        .id();
    let inherited = world.spawn((camera(), ChildOf(offset))).id();
    let visual = world
        .spawn((Transform::from_xyz(2.0, 0.0, 0.0), ChildOf(child)))
        .id();
    for (channel, x) in [(0, 10.0), (1, 20.0)] {
        world.spawn((
            VirtualCamera {
                channel,
                ..VirtualCamera::pbr_3d()
            },
            Transform::from_xyz(x, 0.0, 0.0),
        ));
    }
    advance(&mut app, 16);
    for (camera, x) in [(parent, 10.0), (child, 20.0), (inherited, 110.0)] {
        assert_eq!(
            mapping(&app, camera).camera_world_position(),
            Some(Vec3::X * x)
        );
    }
    assert_eq!(
        app.world().get::<Transform>(child).unwrap().translation,
        Vec3::ZERO
    );
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(inherited)
            .unwrap()
            .translation(),
        Vec3::X * 100.0
    );
    assert_eq!(
        Vec3::from(presentation(&app, visual).unwrap().translation),
        Vec3::X * 22.0
    );
}

#[test]
fn reflected_view_and_high_dpi_pointer_share_the_extracted_child_pose() {
    use nara_app::RuntimeInstance;
    use nara_ecs::bevy_ecs::system::RunSystemOnce;
    use nara_render_frame::{
        RenderFrameBuilder, RenderImagePacket, RenderViewId, ViewLoadOp, WorldInputMapping2d,
        WorldPointer,
        runtime_integration::publish_presented_world_frame,
        view::{AdditionalViews, RenderExtractSet, ViewDimension},
    };
    use nara_window::{PrimaryWindowId, Window, WindowResolution};

    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let generation = runtime.generation();
    runtime.finish().unwrap();
    let mut app = app();
    let window = Window {
        resolution: WindowResolution::new(200, 120).with_scale_factor(2.0),
        focused: true,
        ..Default::default()
    };
    app.insert_resource(PrimaryWindowId(window.id)).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(window.clone());
    let parent = world.spawn((camera(), CameraBrain::default())).id();
    let child = world
        .spawn((
            Camera::pbr_3d(),
            ChildOf(parent),
            Transform::from_xyz(2.0, 1.0, 0.0),
        ))
        .id();
    world.spawn((VirtualCamera::pbr_3d(), Transform::from_xyz(10.0, 3.0, 5.0)));
    let reflection = world.spawn_empty().id();
    let reflection_view = RenderViewId::try_acquire().unwrap();
    let reflection_target = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    app.add_systems(
        CoreStage::Extract,
        (move |mut views: ResMut<AdditionalViews>| {
            let main = views
                .views(ViewDimension::ThreeD)
                .unwrap()
                .iter()
                .find(|view| view.camera_entity == child)
                .unwrap();
            let mapping = main.mapping_3d().unwrap();
            let eye = mapping.camera_world_position().unwrap();
            let mirrored = Vec3::new(eye.x, -eye.y, eye.z);
            let pose = Mat4::from_rotation_translation(Quat::from_rotation_z(PI), mirrored);
            let mapping =
                ViewMapping3d::from_camera(pose, mapping.view_to_clip_matrix().unwrap()).unwrap();
            let view = nara_render_frame::ExtractedView {
                id: reflection_view,
                camera_entity: reflection,
                view_layers: main.view_layers,
                target: reflection_target,
                viewport: main.viewport,
                mapping: mapping.into(),
                order: 0,
                load: ViewLoadOp::Clear(nara_core::Color::BLACK),
            };
            views.extend(ViewDimension::ThreeD, [view]);
        })
        .in_set(RenderExtractSet::AdditionalViews)
        .in_set(SpatialSet::PlanarReflectionViews),
    )
    .unwrap();
    advance(&mut app, 16);

    let world = app.world_mut().unwrap();
    let views = world.resource::<ExtractedViews>();
    let view = |entity| {
        views
            .as_slice()
            .iter()
            .find(|view| view.camera_entity == entity)
            .unwrap()
    };
    let main = view(child);
    let reflected = view(reflection);
    let eye = Vec3::new(12.0, 4.0, 5.0);
    assert_eq!(
        main.mapping_3d().unwrap().camera_world_position(),
        Some(eye)
    );
    assert_eq!(
        reflected.mapping_3d().unwrap().camera_world_position(),
        Some(Vec3::new(12.0, -4.0, 5.0))
    );
    let raster = main
        .world_to_viewport_3d(eye - Vec3::Z * 2.0)
        .unwrap()
        .truncate();
    assert_eq!(raster, Vec2::new(100.0, 60.0));
    let main_ray = main.viewport_to_ray(raster).unwrap();
    let reflected_ray = reflected.viewport_to_ray(raster).unwrap();
    assert_eq!(
        reflected_ray.origin(),
        Vec3::new(
            main_ray.origin().x,
            -main_ray.origin().y,
            main_ray.origin().z
        )
    );
    let main_id = main.id;
    let mut builder = RenderFrameBuilder::new(generation.into(), 1, views);
    builder.primary_window(Some(window.id));
    builder.add_window(&window, false);
    for view in views.as_slice() {
        if let RenderTarget::Image(image) = view.target {
            builder.add_image(RenderImagePacket::new(image, view.viewport.extent()).unwrap());
        }
    }
    let frame = builder.build().unwrap();
    let reflection_packet = frame
        .packets()
        .iter()
        .find(|packet| packet.target().logical_id() == reflection_target)
        .unwrap();
    assert_eq!(
        reflection_packet.views().first().unwrap().mapping_3d(),
        reflected.mapping_3d()
    );
    let packet = frame
        .packets()
        .iter()
        .find(|packet| packet.target().logical_id() == RenderTarget::Window(window.id))
        .unwrap();
    publish_presented_world_frame(world, packet, Some(WorldInputMapping2d::identity()));
    let pointer = world
        .run_system_once(move |pointer: WorldPointer| {
            pointer.topmost_ray_3d(window.id, raster * 0.5).unwrap()
        })
        .unwrap();
    assert_eq!(pointer.camera, child);
    assert_eq!(pointer.view, main_id);
    assert_eq!(pointer.raster_position, raster);
    assert_eq!(pointer.ray, main_ray);
}

#[test]
fn removing_the_last_brain_retires_its_presentation_after_edits() {
    let mut app = app();
    let base = Transform::from_translation(Vec3::new(1.0, 2.0, 3.0)).with_scale(Vec3::splat(2.0));
    let world = app.world_mut().unwrap();
    let camera = world.spawn((camera(), CameraBrain::default(), base)).id();
    world.spawn((
        VirtualCamera::pbr_3d(),
        Transform::from_translation(Vec3::splat(100.0)),
    ));
    advance(&mut app, 16);
    let world = app.world_mut().unwrap();
    let mut local = world.get_mut::<Transform>(camera).unwrap();
    local.translation.y = 4.0;
    local.scale.z = 3.0;
    world.entity_mut(camera).remove::<CameraBrain>();
    assert_eq!(
        world.get::<Transform>(camera),
        Some(&Transform::from_xyz(1.0, 4.0, 3.0).with_scale(Vec3::new(2.0, 2.0, 3.0)))
    );
    advance(&mut app, 0);
    assert_eq!(presentation(&app, camera), None);
    assert_eq!(
        mapping(&app, camera).camera_world_position(),
        Some(Vec3::new(1.0, 4.0, 3.0))
    );
}

#[test]
fn socket_shot_is_sampled_in_the_same_frame_and_drives_rebasing() {
    let mut app = app();
    app.add_plugin(PosePostProcessPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let camera = world.spawn((camera(), CameraBrain::default())).id();
    let joint = world.spawn((Transform::IDENTITY, FloatingOrigin3d)).id();
    let socket = world
        .spawn(BoneSocket::new(BoneSocketTarget::Entity(joint.into())))
        .id();
    let relay = world.spawn((Transform::IDENTITY, ChildOf(socket))).id();
    world.spawn((VirtualCamera::pbr_3d(), ChildOf(relay)));
    advance(&mut app, 16);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(joint)
        .unwrap()
        .translation
        .x = 4100.0;
    advance(&mut app, 16);
    let origin = app.world().resource::<WorldOriginOffset3d>();
    assert_eq!(origin.generation, 1);
    let eye = mapping(&app, camera).camera_world_position().unwrap();
    assert_eq!(origin.local_to_world_f64(eye), [4100.0, 0.0, 0.0]);
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(socket)
            .unwrap()
            .translation(),
        eye
    );
}

#[test]
fn priority_respects_channel_enable_inherited_visibility_and_entity_id() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let primary = world.spawn((camera(), CameraBrain::default())).id();
    let second = world.spawn((camera(), CameraBrain::new(1))).id();
    let tied = [1.0, 2.0].map(|x| {
        world
            .spawn((
                VirtualCamera {
                    priority: 5,
                    ..VirtualCamera::pbr_3d()
                },
                Transform::from_translation(Vec3::X * x),
            ))
            .id()
    });
    let hidden = world.spawn((Transform::IDENTITY, Visibility::Hidden)).id();
    world.spawn((
        VirtualCamera {
            priority: i32::MAX,
            ..VirtualCamera::pbr_3d()
        },
        ChildOf(hidden),
    ));
    world.spawn(VirtualCamera {
        priority: i32::MAX,
        enabled: false,
        ..VirtualCamera::pbr_3d()
    });
    let other = world
        .spawn(VirtualCamera {
            priority: 9,
            channel: 1,
            ..VirtualCamera::pbr_3d()
        })
        .id();

    advance(&mut app, 0);
    let winner = tied
        .into_iter()
        .min_by_key(|entity| entity.to_bits())
        .unwrap();
    assert_eq!(brain(&app, primary).active(), Some(winner));
    assert_eq!(brain(&app, second).active(), Some(other));
    assert_eq!(
        mapping(&app, primary).camera_world_position().unwrap(),
        app.world().get::<Transform>(winner).unwrap().translation
    );
    assert_eq!(app.world().resource::<ExtractedViews>().as_slice().len(), 2);
}

#[test]
fn blend_retargets_from_displayed_pose_and_keeps_valid_reverse_z_lenses() {
    let mut app = app();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((
            camera(),
            CameraBrain::default().with_default_blend(0.5, Easing::Linear),
        ))
        .id();
    let start = spawn_shot(
        &mut app,
        0,
        0.0,
        170_f32.to_radians(),
        perspective(0.8, 0.25, 20.0),
    );
    advance(&mut app, 0);
    let original = mapping(&app, camera);
    let target = spawn_shot(
        &mut app,
        1,
        8.0,
        -170_f32.to_radians(),
        perspective(1.2, 0.75, 80.0),
    );
    app.world_mut().unwrap().entity_mut(start).despawn();
    advance(&mut app, 125);
    assert_eq!(brain(&app, camera).active(), Some(target));
    assert_eq!(brain(&app, camera).blend_progress(), 0.0);
    assert_eq!(mapping(&app, camera), original);

    advance(&mut app, 250);
    let halfway = mapping(&app, camera);
    assert_eq!(brain(&app, camera).blend_progress(), 0.5);
    assert_mapping(
        halfway,
        Mat4::from_rotation_translation(Quat::from_rotation_y(PI), Vec3::X * 4.0),
        perspective(1.0, 0.5, 50.0),
    );
    let ortho = orthographic(6.0, 0.25, 100.0);
    let next = spawn_shot(&mut app, 2, 20.0, PI, ortho);
    app.world_mut()
        .unwrap()
        .get_mut::<VirtualCamera>(target)
        .unwrap()
        .enabled = false;
    advance(&mut app, 125);
    assert_eq!(brain(&app, camera).active(), Some(next));
    assert_eq!(mapping(&app, camera), halfway);
    advance(&mut app, 250);
    assert_mapping(
        mapping(&app, camera),
        Mat4::from_rotation_translation(Quat::from_rotation_y(PI), Vec3::X * 12.0),
        perspective(1.0, 0.5, 50.0),
    );
    advance(&mut app, 250);
    assert_eq!(brain(&app, camera).blend_progress(), 1.0);
    assert_mapping(
        mapping(&app, camera),
        Mat4::from_rotation_translation(Quat::from_rotation_y(PI), Vec3::X * 20.0),
        ortho,
    );

    let last = spawn_shot(&mut app, 3, 22.0, PI, orthographic(10.0, 0.75, 200.0));
    advance(&mut app, 0);
    advance(&mut app, 250);
    assert_mapping(
        mapping(&app, camera),
        Mat4::from_rotation_translation(Quat::from_rotation_y(PI), Vec3::X * 21.0),
        orthographic(8.0, 0.5, 150.0),
    );
    let displayed = mapping(&app, camera);
    for shot in [next, last] {
        app.world_mut().unwrap().entity_mut(shot).despawn();
    }
    advance(&mut app, 125);
    assert_eq!(brain(&app, camera).active(), None);
    assert_eq!(mapping(&app, camera), displayed);
    advance(&mut app, 250);
    advance(&mut app, 250);
    assert_mapping(
        mapping(&app, camera),
        Mat4::IDENTITY,
        CameraProjection::default(),
    );
    assert_eq!(
        app.world().get::<Transform>(camera),
        Some(&Transform::IDENTITY)
    );
    assert_eq!(
        app.world().get::<Camera>(camera).unwrap().projection,
        CameraProjection::default()
    );
}

#[test]
fn fixed_consumers_read_the_rebased_presentation_beside_the_canonical_pose() {
    #[derive(Default, Resource)]
    struct FixedCameraPosition(Vec3);

    let mut app = app();
    app.init_resource::<FixedCameraPosition>().unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        (|cameras: Query<Entity, With<CameraBrain>>,
          poses: Res<CameraPresentationPoses>,
          mut sample: ResMut<FixedCameraPosition>| {
            if let Some(pose) = poses.get(cameras.single().unwrap()) {
                sample.0 = pose.translation.into();
            }
        })
        .in_set(FixedUpdateSet::Finalize)
        .after(SpatialSet::PostRebaseRefresh),
    )
    .unwrap();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((
            camera(),
            CameraBrain::default().with_default_blend(0.5, Easing::Linear),
            FloatingOrigin3d,
        ))
        .id();
    let start = spawn_shot(&mut app, 0, 0.0, 0.0, CameraProjection::default());
    advance(&mut app, 0);
    let end = spawn_shot(&mut app, 1, 4112.0, 0.5, CameraProjection::default());
    advance(&mut app, 0);
    advance(&mut app, 250);

    let origin = app.world().resource::<WorldOriginOffset3d>();
    assert_eq!(origin.generation, 0);
    let world = app.world_mut().unwrap();
    world.entity_mut(camera).remove::<FloatingOrigin3d>();
    let anchor = world
        .spawn((Transform::from_xyz(2048.0, 0.0, 0.0), FloatingOrigin3d))
        .id();
    advance(&mut app, 0);
    let origin = app.world().resource::<WorldOriginOffset3d>();
    assert_eq!(origin.generation, 1);
    let eye = Vec3::from(presentation(&app, camera).unwrap().translation);
    assert_eq!(origin.local_to_world_f64(eye), [2056.0, 0.0, 0.0]);
    assert_eq!(mapping(&app, camera).camera_world_position(), Some(eye));
    assert_eq!(brain(&app, camera).blend_progress(), 0.5);

    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(end)
        .unwrap()
        .translation
        .x += 8.0;
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world().resource::<FixedCameraPosition>().0,
        eye + 4.0 * Vec3::X
    );
    assert_eq!(brain(&app, camera).blend_progress(), 0.5);

    for shot in [start, end, anchor] {
        app.world_mut().unwrap().despawn(shot);
    }
    advance(&mut app, 0);
    advance(&mut app, 250);
    advance(&mut app, 250);
    let eye = app
        .world()
        .get::<GlobalTransform>(camera)
        .unwrap()
        .translation();
    assert_eq!(
        app.world()
            .resource::<WorldOriginOffset3d>()
            .local_to_world_f64(eye),
        [0.0; 3]
    );
    assert_eq!(mapping(&app, camera).camera_world_position(), Some(eye));
}

#[test]
fn virtual_camera_rebase_keeps_blend_progress_pose_and_lens_when_retargeted() {
    #[derive(Component)]
    struct SuspendedCamera;

    let mut app = app();
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<SuspendedCamera>();
    let camera = world
        .spawn((
            camera(),
            CameraBrain::default().with_default_blend(0.5, Easing::Linear),
        ))
        .id();
    let start = spawn_shot(&mut app, 0, 4098.0, 0.0, perspective(0.8, 0.25, 20.0));
    advance(&mut app, 0);
    spawn_shot(&mut app, 1, 4106.0, 1.0, perspective(1.2, 0.75, 80.0));
    app.world_mut().unwrap().entity_mut(start).despawn();
    advance(&mut app, 0);
    advance(&mut app, 125);
    assert_eq!(brain(&app, camera).blend_progress(), 0.25);
    let presented = mapping(&app, camera);
    let before = brain(&app, camera).current_shot().unwrap();

    let world = app.world_mut().unwrap();
    world
        .get_mut::<CameraBrain>(camera)
        .unwrap()
        .default_blend_easing = Easing::SineIn;
    world.entity_mut(camera).insert(SuspendedCamera);
    let anchor = world
        .spawn((FloatingOrigin3d, Transform::from_xyz(2048.0, 0.0, 0.0)))
        .id();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(anchor)
        .unwrap()
        .translation
        .x = 2048.0;
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert_eq!(app.world().resource::<WorldOriginOffset3d>().generation, 2);
    let disabled = brain(&app, camera);
    let rebased = disabled.current_shot().unwrap();
    assert_eq!(disabled.blend_progress(), 0.25);
    assert_eq!(
        Vec3::from(rebased.pose.pbr().unwrap().translation),
        Vec3::X * 4.0
    );
    assert_eq!(
        rebased.pose.pbr().unwrap().matrix3,
        before.pose.pbr().unwrap().matrix3
    );
    assert_eq!(rebased.projection, before.projection);
    assert_eq!(mapping(&app, camera), presented);
    app.world_mut()
        .unwrap()
        .entity_mut(camera)
        .remove::<SuspendedCamera>();

    advance(&mut app, 0);
    assert_eq!(brain(&app, camera).blend_progress(), 0.25);
    assert_mapping(
        mapping(&app, camera),
        Mat4::from_rotation_translation(Quat::from_rotation_y(0.25), Vec3::X * 4.0),
        perspective(0.9, 0.375, 35.0),
    );
    advance(&mut app, 125);
    assert_eq!(brain(&app, camera).blend_progress(), 0.5);
    let halfway = mapping(&app, camera);
    assert_mapping(
        halfway,
        Mat4::from_rotation_translation(Quat::from_rotation_y(0.5), Vec3::X * 6.0),
        perspective(1.0, 0.5, 50.0),
    );

    let last = spawn_shot(&mut app, 2, 0.0001, 0.5, perspective(1.0, 0.5, 50.0));
    advance(&mut app, 0);
    assert_eq!(brain(&app, camera).active(), Some(last));
    assert_eq!(mapping(&app, camera), halfway);
    advance(&mut app, 250);
    advance(&mut app, 250);
    let finished = brain(&app, camera);
    assert_eq!(finished.blend_progress(), 1.0);
    assert_eq!(
        Vec3::from(
            finished
                .current_shot()
                .unwrap()
                .pose
                .pbr()
                .unwrap()
                .translation
        ),
        Vec3::X * 0.0001
    );
}

#[test]
fn cross_origin_blend_rebases_only_the_movable_endpoint() {
    use nara_ecs::Disabled;
    use nara_scene::spatial::OriginExempt;

    let mut app = app();
    let world = app.world_mut().unwrap();
    let camera = world
        .spawn((
            camera(),
            CameraBrain::default().with_default_blend(1.0, Easing::Linear),
        ))
        .id();
    let relay = world.spawn((Disabled, OriginExempt)).id();
    let start = world
        .spawn((
            ChildOf(relay),
            VirtualCamera::pbr_3d(),
            Transform::from_xyz(5.0, 0.0, 0.0),
        ))
        .id();
    advance(&mut app, 0);
    let end = spawn_shot(&mut app, 1, 4107.0, 0.0, CameraProjection::default());
    advance(&mut app, 0);
    advance(&mut app, 250);
    advance(&mut app, 250);
    assert_eq!(brain(&app, camera).blend_progress(), 0.5);
    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xyz(4096.0, 0.0, 0.0)));
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(start)
            .unwrap()
            .translation(),
        Vec3::X * 5.0
    );
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(end)
            .unwrap()
            .translation(),
        Vec3::X * 11.0
    );
    assert_eq!(
        Vec3::from(
            brain(&app, camera)
                .transition()
                .unwrap()
                .from
                .pose
                .pbr()
                .unwrap()
                .translation
        ),
        Vec3::X * 5.0
    );
    assert_eq!(
        Vec3::from(presentation(&app, camera).unwrap().translation),
        Vec3::X * 8.0
    );
    assert_eq!(brain(&app, camera).blend_progress(), 0.5);
    app.update_display_boundary(true).unwrap();
    assert_eq!(
        mapping(&app, camera).camera_world_position(),
        Some(Vec3::X * 8.0)
    );
}

#[test]
fn step_eased_timeline_cut_rebases_at_zero_progress_without_extraction() {
    let mut app = app();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((
            camera(),
            CameraBrain::default().with_default_blend(1.0, Easing::Step),
        ))
        .id();
    let start_lens = perspective(0.8, 0.25, 20.0);
    let end_lens = orthographic(6.0, 0.25, 100.0);
    spawn_shot(&mut app, 1, 4098.0, 0.0, start_lens);
    let target = spawn_shot(&mut app, 0, 4106.0, 0.0, end_lens);
    advance(&mut app, 0);
    app.world_mut()
        .unwrap()
        .get_mut::<CameraBrain>(camera)
        .unwrap()
        .blend_state_mut()
        .queue_cut(target, 0.5);
    advance(&mut app, 0);
    assert_eq!(brain(&app, camera).active(), Some(target));
    assert_eq!(brain(&app, camera).blend_progress(), 0.0);

    app.world_mut()
        .unwrap()
        .get_mut::<CameraBrain>(camera)
        .unwrap()
        .blend_state_mut()
        .queue_cut(target, 0.25);
    let anchor = app
        .world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xyz(4096.0, 0.0, 0.0)))
        .id();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let at_cut = brain(&app, camera);
    assert_eq!(at_cut.active(), Some(target));
    assert_eq!(at_cut.blend_progress(), 0.0);
    let shot = at_cut.current_shot().unwrap();
    assert_eq!(
        Vec3::from(shot.pose.pbr().unwrap().translation),
        Vec3::X * 2.0
    );
    assert_eq!(shot.projection, start_lens);

    advance(&mut app, 0);
    advance(&mut app, 125);
    assert_eq!(brain(&app, camera).blend_progress(), 0.5);
    assert_mapping(
        mapping(&app, camera),
        Mat4::from_translation(Vec3::X * 2.0),
        start_lens,
    );
    advance(&mut app, 125);
    assert_mapping(
        mapping(&app, camera),
        Mat4::from_translation(Vec3::X * 10.0),
        end_lens,
    );
    let world = app.world_mut().unwrap();
    world.get_mut::<Camera>(camera).unwrap().enabled = false;
    world.get_mut::<Transform>(anchor).unwrap().translation.x = -2048.0;
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let inactive = brain(&app, camera);
    assert_eq!(inactive.active(), Some(target));
    assert_eq!(inactive.blend_progress(), 1.0);
    let shot = inactive.current_shot().unwrap();
    assert_eq!(
        Vec3::from(shot.pose.pbr().unwrap().translation),
        Vec3::X * 2058.0
    );
    assert_eq!(shot.projection, end_lens);
}

#[test]
fn replacing_or_manually_advancing_a_disabled_brain_invalidates_its_blend_timing() {
    #[derive(Component)]
    struct SuspendedCamera;

    let mut app = app();
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<SuspendedCamera>();
    let [replaced, edited, tiny] = std::array::from_fn(|_| {
        world
            .spawn((
                camera(),
                CameraBrain::default().with_default_blend(0.5, Easing::Step),
            ))
            .id()
    });
    let lens = perspective(0.8, 0.25, 20.0);
    let start = spawn_shot(&mut app, 0, 4098.0, 0.0, lens);
    advance(&mut app, 0);
    let target = spawn_shot(&mut app, 1, 4106.0, 0.0, orthographic(6.0, 0.25, 100.0));
    advance(&mut app, 0);
    advance(&mut app, 125);
    let old = brain(&app, replaced);
    let shot = old.current_shot().unwrap();
    assert_eq!(old.active(), Some(target));
    assert_eq!(old.blend_progress(), 0.25);

    let mut replacement = CameraBrain::default();
    let state = replacement.blend_state_mut();
    state.retarget(Some(target), shot, 2.0, Easing::Step, true);
    state.advance(0.5, shot, CameraShot::mix);
    state.queue_cut(start, 0.5);
    assert_eq!(replacement.blend_progress(), old.blend_progress());

    let world = app.world_mut().unwrap();
    world
        .entity_mut(replaced)
        .insert((replacement, SuspendedCamera));
    world.get_mut::<Camera>(edited).unwrap().enabled = false;
    world.get_mut::<Camera>(tiny).unwrap().enabled = false;
    let mut tiny_brain = world.get_mut::<CameraBrain>(tiny).unwrap();
    tiny_brain
        .blend_state_mut()
        .advance(1e-9, shot, CameraShot::mix);
    assert_eq!(tiny_brain.blend_progress(), 0.25);
    let mut manual = world.get_mut::<CameraBrain>(edited).unwrap();
    manual
        .blend_state_mut()
        .advance(0.125, shot, CameraShot::mix);
    assert_eq!(manual.blend_progress(), 0.5);
    advance(&mut app, 125);
    assert_eq!(brain(&app, replaced).blend_progress(), 0.25);
    assert_eq!(brain(&app, edited).blend_progress(), 0.5);

    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xyz(4096.0, 0.0, 0.0)));
    app.step_fixed(Duration::from_millis(16)).unwrap();
    for camera in [replaced, edited, tiny] {
        let rebased = brain(&app, camera);
        assert_eq!(rebased.active(), Some(target));
        assert_eq!(rebased.blend_progress(), 1.0);
        let shot = rebased.current_shot().unwrap();
        assert_eq!(
            Vec3::from(shot.pose.pbr().unwrap().translation),
            Vec3::X * 2.0
        );
        assert_eq!(shot.projection, lens);
    }

    app.world_mut()
        .unwrap()
        .entity_mut(replaced)
        .remove::<SuspendedCamera>();
    advance(&mut app, 0);
    assert_eq!(brain(&app, replaced).active(), Some(start));
    assert_eq!(brain(&app, replaced).blend_progress(), 0.0);
    assert_eq!(
        brain(&app, replaced).current_shot().unwrap().projection,
        lens
    );
}

#[test]
fn paused_blend_keeps_its_lens_until_exact_elapsed_time_after_rebase() {
    let mut app = app();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((
            camera(),
            CameraBrain::default().with_default_blend(0.5, Easing::Linear),
        ))
        .id();
    let start_lens = perspective(0.8, 0.25, 20.0);
    let end_lens = orthographic(6.0, 0.25, 100.0);
    spawn_shot(&mut app, 0, 4098.0, 0.0, start_lens);
    advance(&mut app, 0);
    spawn_shot(&mut app, 1, 4106.0, 0.0, end_lens);
    advance(&mut app, 0);
    advance(&mut app, 250);
    app.update_with_delta(Duration::from_nanos(249_999_999))
        .unwrap();
    // The public f32 progress has rounded to one, but the f64 clock is still in the blend.
    assert_eq!(brain(&app, camera).blend_progress(), 1.0);
    assert_eq!(
        brain(&app, camera).current_shot().unwrap().projection,
        start_lens
    );
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(0.0)
        .unwrap();
    world.spawn((FloatingOrigin3d, Transform::from_xyz(4096.0, 0.0, 0.0)));

    app.step_fixed(Duration::from_millis(16)).unwrap();
    let shot = brain(&app, camera).current_shot().unwrap();
    assert_eq!(
        Vec3::from(shot.pose.pbr().unwrap().translation),
        Vec3::X * 10.0
    );
    assert_eq!(shot.projection, start_lens);
    advance(&mut app, 125);
    assert_mapping(
        mapping(&app, camera),
        Mat4::from_translation(Vec3::X * 10.0),
        start_lens,
    );

    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(1.0)
        .unwrap();
    app.update_with_delta(Duration::from_nanos(2)).unwrap();
    assert_mapping(
        mapping(&app, camera),
        Mat4::from_translation(Vec3::X * 10.0),
        end_lens,
    );
}

#[test]
fn live_timeline_cuts_use_named_cameras_bound_entities_and_blend_overrides() {
    let mut app = app();
    app.add_plugins((AnimationPlugin, TimelinePlugin)).unwrap();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((camera(), CameraBrain::default()))
        .id();
    let lens = CameraProjection::default();
    let high = spawn_shot(&mut app, 3, 2.0, 0.0, lens);
    let cut = spawn_shot(&mut app, 1, 10.0, 0.0, lens);
    let blend = spawn_shot(&mut app, 2, 30.0, 0.0, lens);
    let timeline = TimelineAsset::new(
        2.0,
        vec![TimelineTrack::CameraCut {
            markers: vec![
                CameraCutMarker {
                    time_secs: 0.125,
                    camera: TimelineTarget::Named("cut".into()),
                    blend_secs: 0.0,
                },
                CameraCutMarker {
                    time_secs: 0.25,
                    camera: TimelineTarget::Named("binding".into()),
                    blend_secs: 0.5,
                },
            ],
        }],
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    world.entity_mut(cut).insert(Name::new("cut"));
    let timeline = add_asset(world, timeline).unwrap();
    world.spawn((
        TimelinePlayer::new(timeline),
        TimelineBindings {
            named: [("binding".into(), blend)].into(),
            ..Default::default()
        },
    ));
    let eye = |app: &App| mapping(app, camera).camera_world_position().unwrap().x;
    advance(&mut app, 0);
    assert_eq!(brain(&app, camera).active(), Some(high));
    advance(&mut app, 125);
    assert_eq!(brain(&app, camera).active(), Some(cut));
    assert_eq!(eye(&app), 10.0);
    advance(&mut app, 125);
    assert_eq!(brain(&app, camera).active(), Some(blend));
    assert_eq!(eye(&app), 10.0);
    advance(&mut app, 250);
    assert_eq!(brain(&app, camera).blend_progress(), 0.5);
    assert_eq!(eye(&app), 20.0);
    advance(&mut app, 250);
    assert_eq!(eye(&app), 30.0);
    app.world_mut()
        .unwrap()
        .get_mut::<CameraBrain>(camera)
        .unwrap()
        .clear_timeline_override();
    advance(&mut app, 0);
    assert_eq!(brain(&app, camera).active(), Some(high));
    assert_eq!(eye(&app), 30.0);
    advance(&mut app, 250);
    assert_eq!(eye(&app), 2.0);
}

#[test]
fn cuts_without_a_3d_brain_expire_before_the_next_tick() {
    use nara_app::SimClock;

    for (clock, fresh) in [
        (SimClock::Fixed, false),
        (SimClock::Fixed, true),
        (SimClock::Virtual, false),
        (SimClock::Virtual, true),
    ] {
        let mut app = app();
        app.add_plugins((AnimationPlugin, TimelinePlugin)).unwrap();
        let world = app.world_mut().unwrap();
        let preferred = world
            .spawn((
                VirtualCamera {
                    priority: 1,
                    ..VirtualCamera::pbr_3d()
                },
                Transform::IDENTITY,
            ))
            .id();
        let cut = world
            .spawn((VirtualCamera::pbr_3d(), Transform::IDENTITY))
            .id();
        super::schedule_cut(world, cut, clock);
        advance(&mut app, 0);
        advance(&mut app, 20);
        super::assert_cut_buffered(&app, clock);
        let output = app
            .world_mut()
            .unwrap()
            .spawn((camera(), CameraBrain::default()))
            .id();
        if fresh {
            super::schedule_cut(app.world_mut().unwrap(), cut, clock);
        }
        advance(&mut app, 20);
        let active = app.world().get::<CameraBrain>(output).unwrap().active();
        assert_eq!(active, Some(if fresh { cut } else { preferred }));
    }
}

#[test]
fn fixed_timeline_cut_survives_batches_without_3d_presentation() {
    let mut app = app();
    app.add_plugins((AnimationPlugin, TimelinePlugin)).unwrap();
    let output = app
        .world_mut()
        .unwrap()
        .spawn((camera(), CameraBrain::default()))
        .id();
    let preferred = spawn_shot(&mut app, 1, 4.0, 0.0, CameraProjection::default());
    let cut = spawn_shot(&mut app, 0, 10.0, 0.0, CameraProjection::default());
    super::cut_to_self(app.world_mut().unwrap(), cut);
    advance(&mut app, 0);
    assert_eq!(brain(&app, output).active(), Some(preferred));
    super::batch_fixed_camera_cut(&mut app);
    advance(&mut app, 0);
    assert_eq!(brain(&app, output).active(), Some(cut));
    assert_eq!(
        mapping(&app, output).camera_world_position().unwrap(),
        Vec3::X * 10.0
    );
}

#[test]
fn pausing_after_a_cut_does_not_reapply_the_consumed_event() {
    use nara_animation::timeline::TimelineCameraCutEvent;

    let mut app = app();
    app.add_plugins((AnimationPlugin, TimelinePlugin)).unwrap();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn((camera(), CameraBrain::default()))
        .id();
    let lens = CameraProjection::default();
    let preferred = spawn_shot(&mut app, 1, 4.0, 0.0, lens);
    let cut = spawn_shot(&mut app, 0, 10.0, 0.0, lens);
    advance(&mut app, 0);
    let world = app.world_mut().unwrap();
    let timeline = add_asset(world, TimelineAsset::new(1.0, vec![]).unwrap()).unwrap();
    world.write_message(TimelineCameraCutEvent {
        entity: cut,
        timeline,
        camera: Some(cut),
        clock: nara_app::SimClock::Virtual,
        marker: CameraCutMarker {
            time_secs: 0.0,
            camera: TimelineTarget::SelfEntity,
            blend_secs: 0.0,
        },
    });
    advance(&mut app, 16);
    assert_eq!(brain(&app, camera).active(), Some(cut));
    let world = app.world_mut().unwrap();
    world
        .get_mut::<CameraBrain>(camera)
        .unwrap()
        .clear_timeline_override();
    world
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(0.0)
        .unwrap();
    advance(&mut app, 16);
    assert_eq!(brain(&app, camera).active(), Some(preferred));
}

#[test]
fn seeded_shake_keeps_authored_and_global_pose_exact_for_ten_thousand_frames() {
    let mut app = app();
    let authored = Transform::from_translation(Vec3::new(12.0, -3.0, 20.0))
        .with_rotation(Quat::from_rotation_y(0.7));
    let world = app.world_mut().unwrap();
    let (first, same, different) = (23, 23, 24);
    let cameras = [first, same, different].map(|seed| {
        world
            .spawn((
                camera(),
                authored,
                CameraShake {
                    initial_trauma: 0.75,
                    decay: 0.0,
                    seed,
                    ..CameraShake::pbr_3d()
                },
            ))
            .id()
    });
    let [first, same, different] = cameras;
    let base = authored.affine().into();
    let unshaken = CameraProjection::default()
        .view_mapping(base, VIEWPORT)
        .unwrap();
    for _ in 0..10_000 {
        advance(&mut app, 16);
        assert_eq!(mapping(&app, first), mapping(&app, same));
        assert_ne!(mapping(&app, first), mapping(&app, different));
        for camera in cameras {
            assert_eq!(app.world().get::<Transform>(camera), Some(&authored));
            assert_eq!(
                app.world().get::<GlobalTransform>(camera).unwrap().matrix(),
                base
            );
        }
    }
    let shaken = mapping(&app, first);
    assert_ne!(
        shaken.camera_world_position(),
        unshaken.camera_world_position()
    );
    assert!(
        !shaken
            .ray(Vec2::ZERO)
            .unwrap()
            .direction()
            .abs_diff_eq(unshaken.ray(Vec2::ZERO).unwrap().direction(), 1e-4)
    );
    app.world_mut()
        .unwrap()
        .get_mut::<CameraShakeState>(first)
        .unwrap()
        .reset();
    advance(&mut app, 0);
    assert_eq!(mapping(&app, first), unshaken);
    assert_eq!(
        app.world()
            .get::<CameraShakeState>(first)
            .unwrap()
            .elapsed(),
        0.0
    );
}

#[test]
fn trauma_is_quadratic_and_uses_virtual_time_for_phase_and_decay() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let [full, half] = [1.0, 0.5].map(|initial_trauma| {
        world
            .spawn((
                camera(),
                CameraShake {
                    initial_trauma,
                    decay: 1.0,
                    max_translation: Vec3::ONE,
                    ..CameraShake::pbr_3d()
                },
            ))
            .id()
    });
    advance(&mut app, 0);
    let half_position = mapping(&app, half).camera_world_position().unwrap();
    let full_view = mapping(&app, full);
    assert!(half_position.abs_diff_eq(full_view.camera_world_position().unwrap() * 0.25, 1e-6));
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(0.0)
        .unwrap();
    advance(&mut app, 125);
    assert_eq!(mapping(&app, full), full_view);
    assert_eq!(
        app.world().get::<CameraShakeState>(full).unwrap().trauma(),
        1.0
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(0.5)
        .unwrap();
    advance(&mut app, 250);
    let state = app.world().get::<CameraShakeState>(full).unwrap();
    assert_eq!(state.trauma(), 0.875);
    assert_eq!(state.elapsed(), 0.125);
    let shaken = mapping(&app, full);
    let unshaken = CameraProjection::default()
        .view_mapping(Mat4::IDENTITY, VIEWPORT)
        .unwrap();
    assert_ne!(shaken, unshaken);
    app.update_display_boundary(true).unwrap();
    let shaken = mapping(&app, full);
    assert_ne!(shaken, unshaken);
    app.update_display_boundary(true).unwrap();
    assert_eq!(mapping(&app, full), shaken);
    let state = app.world().get::<CameraShakeState>(full).unwrap();
    assert_eq!(state.trauma(), 0.875);
    assert_eq!(state.elapsed(), 0.125);
    let world = app.world_mut().unwrap();
    let mut state = world.get_mut::<CameraShakeState>(full).unwrap();
    state.impulse(f32::NAN);
    state.impulse(5.0);
    assert!(state.is_shaking());
    assert_eq!(state.trauma(), 1.0);
    let settings = *world.get::<CameraShake>(half).unwrap();
    world
        .entity_mut(half)
        .remove::<CameraShake>()
        .insert(settings);
    advance(&mut app, 0);
    assert_eq!(
        app.world().get::<CameraShakeState>(half).unwrap().trauma(),
        0.5
    );
}

#[test]
fn reset_before_first_extraction_suppresses_initial_trauma_until_reinserted() {
    let mut app = app();
    let base_pose = Transform::from_translation(Vec3::new(0.0, 2.0, 6.0));
    let unshaken = CameraProjection::default()
        .view_mapping(base_pose.affine().into(), VIEWPORT)
        .unwrap();
    let cam = app
        .world_mut()
        .unwrap()
        .spawn((
            camera(),
            base_pose,
            CameraShake {
                initial_trauma: 0.9,
                decay: 0.5,
                max_translation: Vec3::ONE,
                ..CameraShake::pbr_3d()
            },
        ))
        .id();
    app.world_mut()
        .unwrap()
        .get_mut::<CameraShakeState>(cam)
        .unwrap()
        .reset();
    advance(&mut app, 0);
    assert_eq!(mapping(&app, cam), unshaken);
    assert_eq!(
        app.world().get::<CameraShakeState>(cam).unwrap().trauma(),
        0.0
    );

    let world = app.world_mut().unwrap();
    let settings = *world.get::<CameraShake>(cam).unwrap();
    world
        .entity_mut(cam)
        .remove::<CameraShake>()
        .insert(settings);
    advance(&mut app, 0);
    assert_ne!(mapping(&app, cam), unshaken);
    assert_eq!(
        app.world().get::<CameraShakeState>(cam).unwrap().trauma(),
        0.9
    );
}

#[test]
fn virtual_camera_with_non_invertible_near_plane_falls_back_cleanly() {
    let mut app = app();
    let world = app.world_mut().unwrap();
    let phys_pose = Transform::from_translation(Vec3::new(0.0, 1.0, 5.0));
    let cam = world
        .spawn((camera(), phys_pose, CameraBrain::default()))
        .id();
    world.spawn((
        VirtualCamera {
            priority: 100,
            projection: Some(CameraProjection::Perspective {
                fov_y: std::f32::consts::FRAC_PI_3,
                near: 1e-40,
                far: None,
            }),
            ..VirtualCamera::pbr_3d()
        },
        Transform::default(),
    ));
    advance(&mut app, 16);
    let expected = CameraProjection::default()
        .view_mapping(Transform::default().affine().into(), VIEWPORT)
        .unwrap();
    assert_eq!(mapping(&app, cam), expected);
}
