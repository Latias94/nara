use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, RuntimeControl, RuntimeControlRequestResult,
    RuntimeInstance,
};
use nara_core::{Color, Mat3, Vec2};
use nara_ecs::{Component, Entity, Query, Resource, With, World, schedule::IntoScheduleConfigs};
use nara_render_2d::Camera;
use nara_render_2d::sprite::Sprite;
use nara_render_2d::sprite_render::{SpriteRenderPlugin, batching::ExtractedSprites};
use nara_render_core::{
    ExtractedViews, RenderImage2d, RenderPlugin, RenderTarget, ViewportRect,
    image::ImagePreparePlugin,
};
use nara_scene::spatial::{ChildOf, GlobalTransform, SpatialPlugin, Transform};
use std::time::Duration;

#[derive(Component)]
struct MovingSprite;

fn advance_sprite(mut sprites: Query<&mut Transform, With<MovingSprite>>) {
    for mut transform in &mut sprites {
        transform.translation.x += 8.0;
    }
}

#[test]
fn fixed_motion_is_extracted_from_the_latest_global_without_mutating_simulation() {
    let (app, sprite) = motion_scene();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    let step = FixedTime::DEFAULT_TIMESTEP;
    runtime.drive(step).unwrap();
    runtime.drive(step / 2).unwrap();
    let rendered = rendered_center(&runtime, sprite);
    runtime.drive(Duration::ZERO).unwrap();
    let rendered_again = rendered_center(&runtime, sprite);
    let simulation = runtime.world().get::<Transform>(sprite).unwrap().xy();
    let simulation_global = runtime
        .world()
        .get::<GlobalTransform>(sprite)
        .unwrap()
        .translation()
        .truncate();
    let tick = runtime.world().resource::<FixedTime>().tick();
    // Physically retire before the behavioral assertion so a red result remains readable.
    runtime.finish().unwrap();

    assert_eq!(tick, 1);
    assert_eq!(simulation, Vec2::new(8.0, 0.0));
    assert_eq!(simulation_global, simulation);
    assert_eq!(rendered, simulation_global);
    assert_eq!(rendered_again, rendered);
}

fn presentation_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        RenderPlugin::default(),
        nara_render_2d::FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    app.add_systems(
        CoreStage::FixedUpdate,
        advance_sprite.in_set(FixedUpdateSet::Simulate),
    )
    .unwrap();
    app
}

fn camera() -> Camera {
    Camera {
        target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
        viewport: Some(ViewportRect::new(0, 0, 100, 100).unwrap()),
        projection: nara_render_data::CameraProjection::Orthographic {
            height: 100.0,
            zoom: 1.0,
            near: 0.1,
            far: 1000.0,
        },
        ..Default::default()
    }
}

fn motion_scene() -> (App, Entity) {
    let mut app = presentation_app();
    let world = app.world_mut().unwrap();
    world.spawn((camera(), Transform::default()));
    let sprite = world
        .spawn((
            MovingSprite,
            Sprite::from_color(Vec2::ONE, Color::WHITE),
            Transform::default(),
        ))
        .id();
    (app, sprite)
}

fn rendered_center(runtime: &RuntimeInstance, entity: Entity) -> Vec2 {
    runtime
        .world()
        .resource::<ExtractedSprites>()
        .as_slice()
        .iter()
        .find(|item| item.entity == entity)
        .unwrap()
        .world_center
}

#[test]
fn strict_render_schedules_publish_affine_and_optional_order_before_extraction() {
    use nara_app::StartupStage;
    use nara_core::{Quat, Vec3};
    use nara_ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings, ScheduleLabel};
    use nara_scene::spatial::{
        FloatingOrigin3d, GlobalRenderOrder2d, RenderOrder2d, WorldOriginOffset3d,
        WorldOriginRebase,
    };

    let mut app = presentation_app();
    app.add_plugin(nara_asset::AssetPlugin).unwrap();
    #[cfg(feature = "wgpu")]
    app.add_plugin(nara_render_2d::mesh2d::Mesh2dPlugin)
        .unwrap();
    app.add_plugin(nara_render_2d::particles::ParticlePlugin)
        .unwrap();
    #[cfg(feature = "animation")]
    app.add_plugins((
        nara_render_2d::animation::SpriteAnimationPlugin,
        nara_render_2d::animation::SpriteAnimation2dProjectionPlugin,
    ))
    .unwrap();
    let schedules = [
        StartupStage::Scene.intern(),
        CoreStage::FixedUpdate.intern(),
        CoreStage::PostUpdate.intern(),
        CoreStage::Extract.intern(),
        WorldOriginRebase.intern(),
    ];
    for label in schedules {
        app.set_schedule_build_settings(
            label,
            ScheduleBuildSettings {
                ambiguity_detection: LogLevel::Error,
                ..Default::default()
            },
        )
        .unwrap();
        let report = app.inspect_schedule(label).unwrap();
        assert!(report.ambiguities.is_empty(), "{report:#?}");
    }

    let world = app.world_mut().unwrap();
    world.spawn((camera(), Transform::from_xy(2048.0, 0.0), FloatingOrigin3d));
    let group_pose = Transform::from_xyz(2048.0, 4.0, 880.0).with_scale(Vec3::new(-2.0, 3.0, 1.0));
    let group = world
        .spawn((
            group_pose,
            RenderOrder2d {
                sub_order: 1.25,
                ..Default::default()
            },
        ))
        .id();
    let relay = world.spawn(ChildOf(group)).id();
    let child_pose = Transform::from_xy(1.0, -1.0).with_rotation(Quat::from_rotation_z(0.5));
    let child = world
        .spawn((
            Sprite::from_color(Vec2::splat(2.0), Color::WHITE),
            child_pose,
            ChildOf(relay),
        ))
        .id();
    world.spawn((
        Sprite::from_color(Vec2::ONE, Color::WHITE),
        Transform::from_scale(Vec3::new(0.0, 1.0, 1.0)),
    ));
    world.spawn((
        Sprite::from_color(Vec2::ONE, Color::WHITE),
        Transform::from_xyz(f32::INFINITY, 0.0, 0.0),
    ));
    app.update_with_delta(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert_eq!(app.world().resource::<WorldOriginOffset3d>().generation, 1);
    let check = |app: &App, depth| {
        let world = app.world();
        let [quad] = world.resource::<ExtractedSprites>().as_slice() else {
            panic!("expected one finite draw")
        };
        let expected = group_pose.affine() * child_pose.affine();
        assert_eq!(quad.entity, child);
        assert_eq!(quad.world_z, depth);
        assert_eq!(
            quad.world_x_axis,
            Vec3::from(expected.matrix3.x_axis).truncate()
        );
        assert_eq!(
            quad.world_y_axis,
            Vec3::from(expected.matrix3.y_axis).truncate()
        );
        assert!(quad.world_x_axis.perp_dot(quad.world_y_axis) < 0.0);
        assert!(quad.world_x_axis.dot(quad.world_y_axis).abs() > 0.1);
        assert!(world.get::<RenderOrder2d>(child).is_none());
        assert!(world.get::<GlobalRenderOrder2d>(child).is_none());
    };
    check(&app, 1.25);
    app.world_mut()
        .unwrap()
        .entity_mut(group)
        .remove::<RenderOrder2d>();
    app.update_with_delta(Duration::ZERO).unwrap();
    check(&app, 0.0);
    assert!(app.world().get::<GlobalRenderOrder2d>(group).is_none());
}

#[derive(Component)]
struct MovingParent;

fn advance_parent(mut parents: Query<&mut Transform, With<MovingParent>>) {
    for mut transform in &mut parents {
        transform.set_xy(Vec2::new(10.0, 20.0));
        transform.rotation = nara_core::Quat::from_rotation_z(std::f32::consts::FRAC_PI_2);
        transform.scale = nara_core::Vec3::new(2.0, 1.0, 1.0);
    }
}

#[test]
fn latest_parent_global_aligns_the_camera_sprite_and_tile_geometry() {
    let mut app = presentation_app();
    app.add_systems(
        CoreStage::FixedUpdate,
        advance_parent.in_set(FixedUpdateSet::Simulate),
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let parent = world.spawn((MovingParent, Transform::default())).id();
    let camera_local = Transform {
        translation: Vec2::new(3.0, 4.0).extend(0.0),
        rotation: nara_core::Quat::from_rotation_z(0.25),
        scale: Vec2::new(0.8, 1.2).extend(1.0),
    };
    world.spawn((camera(), camera_local, ChildOf(parent)));
    let sprite = world
        .spawn((
            MovingSprite,
            Sprite::from_color(Vec2::ONE, Color::WHITE),
            Transform::from_translation(Vec2::new(10.0, 1.0).extend(0.0)),
            ChildOf(parent),
        ))
        .id();
    let mut tilemap = nara_render_2d::tilemap::Tilemap::new(Vec2::ONE);
    tilemap.set_cell(
        nara_render_2d::tilemap::TileCoord::new(0, 0),
        nara_render_2d::tilemap::TileCell::new(nara_render_2d::tilemap::TileIndex::new(0)),
    );
    let tile = world
        .spawn((tilemap, Transform::from_xy(-2.0, 0.0), ChildOf(parent)))
        .id();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime
        .drive(FixedTime::DEFAULT_TIMESTEP + FixedTime::DEFAULT_TIMESTEP / 2)
        .unwrap();
    let sprite_center = rendered_center(&runtime, sprite);
    let tile_center = rendered_center(&runtime, tile);
    let view = runtime.world().resource::<ExtractedViews>().as_slice()[0];
    let camera_origin = view.mapping_2d().unwrap().clip_to_world(Vec2::ZERO);
    let camera_point = view
        .mapping_2d()
        .unwrap()
        .clip_to_world(Vec2::new(0.5, -0.5));
    let simulation = runtime
        .world()
        .get::<GlobalTransform>(sprite)
        .unwrap()
        .translation()
        .truncate();
    runtime.finish().unwrap();

    let parent_current = Mat3::from_scale_angle_translation(
        Vec2::new(2.0, 1.0),
        std::f32::consts::FRAC_PI_2,
        Vec2::new(10.0, 20.0),
    );
    let camera_point_world = |point: Vec2| {
        parent_current.transform_point2(camera_local.transform_point(point.extend(0.0)).truncate())
    };
    assert!(sprite_center.abs_diff_eq(
        parent_current.transform_point2(Vec2::new(18.0, 1.0)),
        1.0e-5
    ));
    assert!(tile_center.abs_diff_eq(
        parent_current.transform_point2(Vec2::new(-1.5, 0.5)),
        1.0e-5
    ));
    assert!(camera_origin.abs_diff_eq(camera_point_world(Vec2::ZERO), 1.0e-5));
    assert!(camera_point.abs_diff_eq(camera_point_world(Vec2::new(25.0, -25.0)), 2.0e-5));
    assert_eq!(simulation, sprite_center);
}

#[derive(Default, Resource)]
struct AuthoringEdit {
    pending: Option<Entity>,
    newborn: Option<Entity>,
}

fn apply_authoring_edit(world: &mut World) {
    let Some(entity) = world.resource_mut::<AuthoringEdit>().pending.take() else {
        return;
    };
    world
        .get_mut::<Transform>(entity)
        .unwrap()
        .set_xy(Vec2::new(40.0, 0.0));
    let newborn = world
        .spawn((
            Sprite::from_color(Vec2::ONE, Color::WHITE),
            Transform::from_translation(Vec2::new(80.0, 0.0).extend(0.0)),
        ))
        .id();
    world.resource_mut::<AuthoringEdit>().newborn = Some(newborn);
}

#[test]
fn resuming_after_a_paused_step_does_not_rewind_the_displayed_transform() {
    let (app, sprite) = motion_scene();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime
        .drive(FixedTime::DEFAULT_TIMESTEP + FixedTime::DEFAULT_TIMESTEP / 2)
        .unwrap();
    runtime.request_control(RuntimeControl::Pause);
    runtime.drive(Duration::ZERO).unwrap();
    runtime.request_control(RuntimeControl::StepFixedTick);
    runtime.drive(Duration::ZERO).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let stepped = rendered_center(&runtime, sprite);
    runtime.request_control(RuntimeControl::Resume);
    runtime.drive(Duration::ZERO).unwrap();
    let resumed = rendered_center(&runtime, sprite);
    runtime.finish().unwrap();

    assert_eq!(stepped, Vec2::new(16.0, 0.0));
    assert_eq!(
        resumed, stepped,
        "resuming must not show an older fixed sample"
    );
}

#[test]
fn paused_step_and_authoring_changes_display_current_and_reset_new_entities() {
    let (mut app, sprite) = motion_scene();
    app.init_resource::<AuthoringEdit>().unwrap();
    app.add_systems(CoreStage::First, apply_authoring_edit)
        .unwrap();
    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime
        .drive(FixedTime::DEFAULT_TIMESTEP + FixedTime::DEFAULT_TIMESTEP / 2)
        .unwrap();
    assert!(matches!(
        runtime.request_control(RuntimeControl::Pause),
        RuntimeControlRequestResult::Accepted(_)
    ));
    runtime.drive(Duration::ZERO).unwrap();
    let paused = rendered_center(&runtime, sprite);
    assert!(matches!(
        runtime.request_control(RuntimeControl::StepFixedTick),
        RuntimeControlRequestResult::Accepted(_)
    ));
    runtime.drive(Duration::ZERO).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let stepped = rendered_center(&runtime, sprite);
    let queued = runtime
        .apply_command(move |world: &mut World| {
            world.resource_mut::<AuthoringEdit>().pending = Some(sprite);
        })
        .unwrap();
    assert!(queued.post_operation_fault.is_none());
    runtime.drive(Duration::ZERO).unwrap();
    let edited = rendered_center(&runtime, sprite);
    let newborn = runtime.world().resource::<AuthoringEdit>().newborn.unwrap();
    let newborn_center = rendered_center(&runtime, newborn);
    assert!(matches!(
        runtime.request_control(RuntimeControl::Resume),
        RuntimeControlRequestResult::Accepted(_)
    ));
    runtime.drive(Duration::ZERO).unwrap();
    let resumed = rendered_center(&runtime, sprite);
    runtime.finish().unwrap();
    assert_eq!(paused, Vec2::new(8.0, 0.0));
    assert_eq!(stepped, Vec2::new(16.0, 0.0));
    assert_eq!(edited, Vec2::new(40.0, 0.0));
    assert_eq!(newborn_center, Vec2::new(80.0, 0.0));
    assert_eq!(resumed, edited);
}
