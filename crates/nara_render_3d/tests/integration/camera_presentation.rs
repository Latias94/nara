use std::time::Duration;

use nara_app::{App, CoreStage};
use nara_camera_rig::{CameraBrain, CameraRigPlugin, VirtualCamera};
use nara_core::{Vec2, Vec3};
use nara_ecs::{
    ChildOf, IntoScheduleConfigs, Res, ResMut, Resource,
    bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings},
};
use nara_input::InputPlugin;
use nara_picking::{Pickable3d, RayPick3d, RayPick3dPlugin, RayPickHit3d, RayPickQuery3d};
use nara_render_3d::{Camera, Mesh3d, Render3dPlugins, geometry};
use nara_render_3d_extract::gpu::{instances::InstanceTable, lod::LodViews};
use nara_render_core::{ExtractedViews, RenderImage2d, RenderTarget, ViewportRect};
use nara_scene::{
    Easing,
    spatial::{GlobalTransform, SpatialExtractSet, Transform},
};

#[derive(Default, Resource)]
struct CenterHit(Option<RayPickHit3d>);

fn pick_center(views: Res<ExtractedViews>, picker: RayPickQuery3d, mut hit: ResMut<CenterHit>) {
    let mapping = views.as_slice()[0].mapping_3d().unwrap();
    hit.0 = picker.cast(
        mapping.ray(Vec2::ZERO).unwrap(),
        RayPick3d {
            physics: None,
            ..Default::default()
        },
    );
}

#[test]
fn directed_camera_rotation_preserves_world_space_celestial_lighting() {
    use nara_core::Quat;
    use nara_render_3d::{DayNightCycle3d, DayNightMoonLight, DayNightSunLight};
    use nara_render_data::{RenderLayers, ShadowConfig3d, light_extraction::SceneLights};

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

#[test]
fn directed_camera_children_extract_and_pick_without_mutating_canonical_poses() {
    let mut app = App::new();
    app.add_plugins(Render3dPlugins).unwrap();
    app.add_plugins((InputPlugin, CameraRigPlugin, RayPick3dPlugin))
        .unwrap();
    for stage in [
        CoreStage::FixedUpdate,
        CoreStage::PostUpdate,
        CoreStage::Extract,
    ] {
        app.set_schedule_build_settings(
            stage,
            ScheduleBuildSettings {
                ambiguity_detection: LogLevel::Error,
                ..Default::default()
            },
        )
        .unwrap();
    }
    app.init_resource::<CenterHit>().unwrap();
    app.add_systems(
        CoreStage::Extract,
        pick_center
            .in_set(SpatialExtractSet::PublishViews)
            .before(nara_render_data::AtmosphereSet::Pbr),
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let camera = world
        .spawn((
            Camera {
                viewport: ViewportRect::new(0, 0, 100, 100),
                ..Camera::pbr_3d().with_target(RenderTarget::Image(
                    RenderImage2d::allocate_handle().unwrap(),
                ))
            },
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
            Transform::from_xyz(20.0, 0.0, 0.0),
        ))
        .id();
    let child = world
        .spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
            Pickable3d::Triangles,
            Transform::from_xyz(0.0, 0.0, -3.0),
            ChildOf(camera),
        ))
        .id();
    let mut table = InstanceTable::default();
    for (enabled, attached, expected) in [
        (true, true, 20.0),
        (true, true, 20.0),
        (false, true, 100.0),
        (true, true, 20.0),
        (true, false, 100.0),
    ] {
        let world = app.world_mut().unwrap();
        world.get_mut::<VirtualCamera>(director).unwrap().enabled = enabled;
        if !attached {
            world.entity_mut(camera).remove::<CameraBrain>();
        }
        app.update_with_delta(Duration::from_millis(20)).unwrap();
        let world = app.world();
        table.begin_extraction();
        table.sync(world, &LodViews::default());
        assert_eq!(table.capacity_error, None);
        let draw = &table.draws[table.order[0]];
        assert_eq!(draw.entity, child);
        assert_eq!(
            Vec3::from(draw.transform.translation),
            Vec3::new(expected, 0.0, -3.0)
        );
        let hit = world.resource::<CenterHit>().0.unwrap();
        assert_eq!(hit.entity, child);
        assert!((hit.point.x - expected).abs() < 1.0e-4);
        for entity in [camera, child] {
            assert_eq!(
                world
                    .get::<GlobalTransform>(entity)
                    .unwrap()
                    .translation()
                    .x,
                100.0
            );
        }
    }
}
