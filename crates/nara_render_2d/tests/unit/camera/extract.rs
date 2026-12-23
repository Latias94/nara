use std::time::Duration;

use nara_app::{App, CoreStage};
use nara_ecs::{
    IntoScheduleConfigs, Res,
    bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings},
};
use nara_render_core::{ExtractedViews, RenderImage2d, RenderPlugin, RenderTarget, ViewportRect};
use nara_scene::spatial::{SpatialExtractSet, SpatialPlugin};

use super::{Camera, FlatViewPlugin};

#[test]
fn pure_2d_publishes_merged_views_under_strict_ambiguity_detection() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, RenderPlugin::default(), FlatViewPlugin))
        .unwrap();
    app.set_schedule_build_settings(
        CoreStage::Extract,
        ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        },
    )
    .unwrap();
    let target = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let viewport = ViewportRect::new(0, 0, 64, 32).unwrap();
    let camera = app
        .world_mut()
        .unwrap()
        .spawn(Camera {
            target,
            viewport: Some(viewport),
            ..Default::default()
        })
        .id();
    app.add_systems(
        CoreStage::Extract,
        (move |views: Res<ExtractedViews>| {
            let [view] = views.as_slice() else {
                panic!("expected one published view");
            };
            assert_eq!(view.camera_entity, camera);
            assert_eq!(view.target, target);
            assert_eq!(view.viewport, viewport);
            assert!(view.mapping_2d().is_some());
        })
        .in_set(SpatialExtractSet::PublishViews),
    )
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
}

#[test]
fn mixed_camera_preparation_only_publishes_flat_views_and_renews_identity() {
    use nara_core::{Affine3A, Vec2, Vec3};
    use nara_render_data::{CameraPipelines, CameraPresentationPoses, RenderLayers};
    use nara_scene::components::CameraKind;
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, RenderPlugin::default(), FlatViewPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let mut installed = world.resource_mut::<CameraPipelines>();
    assert!(installed.require(CameraKind::Flat2d).is_ok());
    assert!(installed.require(CameraKind::Pbr3d).is_err());
    installed.register(CameraKind::Pbr3d);
    let viewport = ViewportRect::new(0, 0, 80, 60).unwrap();
    let flat = Camera::flat_2d()
        .with_viewport(viewport)
        .with_render_layers(RenderLayers::layer(3));
    let pbr = Camera::pbr_3d().with_viewport(viewport);
    world.spawn(pbr);
    let entity = world.spawn((flat, RenderLayers::NONE)).id();
    world
        .resource_mut::<CameraPresentationPoses>()
        .insert_pose(entity, Affine3A::from_translation(Vec3::X));
    app.update_with_delta(Duration::ZERO).unwrap();
    let views = app.world().resource::<ExtractedViews>();
    assert_eq!(views.len(), 1);
    let view = views.as_slice()[0];
    assert_eq!(view.camera_entity, entity);
    assert_eq!(view.view_layers, flat.render_layers.mask());
    assert_eq!(
        view.mapping_2d().unwrap().clip_to_world(Vec2::ZERO),
        Vec2::X
    );
    for next in [pbr, flat] {
        *app.world_mut().unwrap().get_mut::<Camera>(entity).unwrap() = next;
        app.update_with_delta(Duration::ZERO).unwrap();
        let views = app.world().resource::<ExtractedViews>();
        if next.pbr().is_some() {
            assert!(views.is_empty());
        } else {
            assert_ne!(views.as_slice()[0].id, view.id);
        }
    }
}

#[test]
fn missing_global_transform_fails_camera_capture() {
    use nara_ecs::bevy_ecs::system::RunSystemOnce;
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, RenderPlugin::default(), FlatViewPlugin))
        .unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(Camera::flat_2d().with_viewport(ViewportRect::new(0, 0, 64, 32).unwrap()))
        .id();
    app.update().unwrap();
    let world = app.world_mut().unwrap();
    let dimension = nara_render_core::ViewDimension::TwoD;
    assert_eq!(
        world
            .resource::<super::AdditionalViews>()
            .views(dimension)
            .unwrap()
            .len(),
        1
    );
    world.entity_mut(entity).remove::<super::GlobalTransform>();
    let error = world
        .run_system_once::<_, (), _>(super::prepare_views)
        .unwrap_err();
    assert!(
        error.to_string().contains("has no GlobalTransform"),
        "{error}"
    );
    assert!(
        world
            .resource::<super::AdditionalViews>()
            .views(dimension)
            .is_none()
    );
}
