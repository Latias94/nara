use std::{sync::Arc, time::Duration};

use nara_animation::MeshSkin3d;
use nara_app::RuntimeTimeSettings;
use nara_asset::model::{SkeletonAsset, SkeletonJoint};
use nara_camera_rig::{CameraBrain3d, CameraRig3dPlugin, VirtualCamera3d};
use nara_core::{Affine3A, Vec3};
use nara_ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings};
use nara_render_3d::{Camera3d, Render3dPlugins};
use nara_scene::{
    Easing,
    spatial::{ChildOf, FloatingOrigin3d, GlobalTransform, Transform, WorldOriginOffset3d},
};

use super::*;

#[test]
fn paused_skeleton_follows_directed_camera_edits_cuts_and_rebase() {
    let mut app = App::new();
    app.add_plugins(Render3dPlugins).unwrap();
    app.add_plugins((
        nara_input::InputPlugin,
        CameraRig3dPlugin,
        nara_render_core::gpu::DebugDrawPlugin,
        DeveloperGeometryPlugin,
    ))
    .unwrap();
    app.set_schedule_build_settings(
        CoreStage::Extract,
        ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        },
    )
    .unwrap();
    let report = app.inspect_schedule(CoreStage::Extract).unwrap();
    assert!(report.ambiguities.is_empty(), "{report:#?}");
    let world = app.world_mut().unwrap();
    world.resource_mut::<DebugDrawLayers>().skeletons = true;
    let anchor = world.spawn((FloatingOrigin3d, Transform::IDENTITY)).id();
    let camera = world
        .spawn((
            Camera3d::default(),
            CameraBrain3d::default().with_default_blend(0.0, Easing::Linear),
            Transform::from_xyz(100.0, 0.0, 0.0),
        ))
        .id();
    let first = world
        .spawn((
            VirtualCamera3d {
                priority: 1,
                ..Default::default()
            },
            Transform::from_xyz(20.0, 0.0, 0.0),
        ))
        .id();
    world.spawn((
        VirtualCamera3d::default(),
        Transform::from_xyz(8030.0, 0.0, 0.0),
    ));
    let root = world
        .spawn((ChildOf(camera), Transform::from_translation(Vec3::NEG_Z)))
        .id();
    let tip = world
        .spawn((ChildOf(root), Transform::from_translation(Vec3::Y)))
        .id();
    let joint = |name: &str, parent| SkeletonJoint {
        name: name.into(),
        parent,
        local_transform: Affine3A::IDENTITY,
        inverse_bind: Affine3A::IDENTITY,
    };
    let skeleton =
        Arc::new(SkeletonAsset::new(vec![joint("root", None), joint("tip", Some(0))]).unwrap());
    world.spawn((
        ChildOf(camera),
        Transform::IDENTITY,
        MeshSkin3d::new(skeleton, vec![root, tip]).unwrap(),
    ));

    let check = |app: &mut App, paused, x, height, generation| {
        app.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_paused(paused);
        let frame = app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(frame.status.simulation_paused, paused);
        assert_eq!(frame.status.fixed_steps, 0);
        let world = app.world();
        assert_eq!(
            world.resource::<WorldOriginOffset3d>().generation,
            generation
        );
        let lines = world.resource::<DeveloperDebugGeometry>().three_d.lines();
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0].points,
            [Vec3::new(x, 0.0, -1.0), Vec3::new(x, height, -1.0)]
        );
        let canonical = world.get::<GlobalTransform>(tip).unwrap().translation();
        assert_eq!(
            canonical,
            Vec3::new(if generation == 0 { 100.0 } else { -7900.0 }, height, -1.0)
        );
    };
    check(&mut app, false, 20.0, 1.0, 0);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(tip)
        .unwrap()
        .translation
        .y = 2.0;
    check(&mut app, true, 20.0, 2.0, 0);
    app.world_mut()
        .unwrap()
        .get_mut::<VirtualCamera3d>(first)
        .unwrap()
        .enabled = false;
    check(&mut app, true, 8030.0, 2.0, 0);
    // PostUpdate owns the origin barrier. Resume for one zero-tick frame, then pause again.
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(anchor)
        .unwrap()
        .translation
        .x = 8000.0;
    check(&mut app, false, 30.0, 2.0, 1);
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(tip)
        .unwrap()
        .translation
        .y = 3.0;
    check(&mut app, true, 30.0, 3.0, 1);
}
