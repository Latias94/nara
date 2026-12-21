use std::time::Duration;

use nara_app::{App, CoreStage};
use nara_ecs::{
    IntoScheduleConfigs, Res,
    bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings},
};
use nara_render_core::{ExtractedViews, RenderImage2d, RenderPlugin, RenderTarget, ViewportRect};
use nara_scene::spatial::{SpatialExtractSet, SpatialPlugin};

use super::{Camera2d, Camera2dPlugin};

#[test]
fn pure_2d_publishes_merged_views_under_strict_ambiguity_detection() {
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, RenderPlugin::default(), Camera2dPlugin))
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
        .spawn(Camera2d {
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
