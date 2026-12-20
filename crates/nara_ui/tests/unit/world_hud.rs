use std::time::Duration;

use nara_app::App;
use nara_asset::AssetPlugin;
use nara_core::{Mat3, Mat4, Vec2, Vec3, camera::rh::proj::directx};
use nara_input::InputPlugin;
use nara_render_core::{
    ExtractedView, ExtractedViews, RenderTarget, RenderViewId, ViewMapping, ViewMapping2d,
    ViewMapping3d, ViewportRect,
};
use nara_scene::spatial::{
    GlobalTransform2d, GlobalTransform3d, InheritedVisibility, Transform2d, Transform3d,
};
use nara_ui::{
    FloatingText, ProjectedWorldHud, RenderLayers, UiPlugin, UiValue, WorldBar, WorldHudContent,
    WorldLabel,
};

fn app_with_view(mapping: impl Into<ViewMapping>) -> App {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    let camera = app.world_mut().unwrap().spawn_empty().id();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        RenderTarget::PrimaryWindow,
        ViewportRect::new(10, 20, 200, 100).unwrap(),
        mapping,
        0,
        None,
    ));
    app.insert_resource(views).unwrap();
    app
}

fn mapping_2d() -> ViewMapping2d {
    ViewMapping2d::from_orthographic_half_extents(Mat3::IDENTITY, Vec2::new(10.0, 5.0)).unwrap()
}

#[test]
fn two_dimensional_batch_clamps_anchors_filters_visibility_and_clears_stale_rows() {
    let mut app = app_with_view(mapping_2d());
    let world = app.world_mut().unwrap();
    let mut label = WorldLabel::new("Name");
    label.offset = Vec3::new(1.0, 2.0, 0.0);
    let mut bar = WorldBar::health();
    bar.value = 1.5;
    bar.offset = Vec3::new(20.0, -30.0, 0.0);
    let host = world
        .spawn((
            GlobalTransform2d::from_transform(Transform2d::from_xyz(1.0, 1.0, 0.0)),
            label,
            bar,
        ))
        .id();
    world.spawn((
        GlobalTransform2d::IDENTITY,
        WorldLabel::new("hidden"),
        InheritedVisibility::HIDDEN,
    ));
    world.spawn((
        GlobalTransform2d::IDENTITY,
        WorldLabel::new("layer"),
        RenderLayers::layer(1),
    ));
    world.spawn((
        GlobalTransform2d::IDENTITY,
        WorldLabel {
            visible: false,
            ..WorldLabel::new("off")
        },
    ));
    world.spawn((
        GlobalTransform2d::IDENTITY,
        WorldBar {
            offset: Vec3::X,
            max_distance: 0.5,
            ..bar
        },
    ));
    app.update_with_delta(Duration::ZERO).unwrap();
    let hud = app.world().resource::<ProjectedWorldHud>();
    assert_eq!(hud.items().len(), 2);
    assert_eq!(hud.items()[0].entity, host);
    assert!(
        hud.items()[0]
            .position
            .abs_diff_eq(Vec2::new(130.0, 40.0), 1e-4)
    );
    assert_eq!(hud.items()[1].position, Vec2::new(210.0, 120.0));
    assert!(matches!(
        hud.items()[1].content,
        WorldHudContent::Bar { value: 1.0, .. }
    ));
    let UiValue::List(rows) = hud.overlay_rows(hud.items()[0].view, 2.0) else {
        panic!()
    };
    assert_eq!(rows.len(), 2);
    let UiValue::List(fields) = &rows[1] else {
        panic!()
    };
    assert_eq!(fields[2].as_f64(), Some(105.0));
    assert_eq!(fields[7].as_f64(), Some(36.0));
    app.world_mut()
        .unwrap()
        .resource_mut::<ExtractedViews>()
        .clear();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        app.world()
            .resource::<ProjectedWorldHud>()
            .items()
            .is_empty()
    );
}

#[test]
fn hundreds_of_labels_are_batched_in_stable_order_per_view() {
    let mut app = app_with_view(mapping_2d());
    let world = app.world_mut().unwrap();
    let mut views = world.resource_mut::<ExtractedViews>();
    let first = views.as_slice()[0];
    let second = ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        viewport: ViewportRect::new(210, 20, 200, 100).unwrap(),
        ..first
    };
    views.push(second);
    for index in 0..256 {
        let mut host = world.spawn((GlobalTransform2d::IDENTITY, WorldLabel::new("Name")));
        if index % 2 == 0 {
            host.insert(WorldBar::health());
        }
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let batch = app.world().resource::<ProjectedWorldHud>().items();
    assert_eq!(batch.len(), 768);
    let (left, right) = batch.split_at(384);
    assert!(left.windows(2).all(|pair| pair[0].entity <= pair[1].entity));
    for (a, b) in left.iter().zip(right) {
        assert_eq!(a.entity, b.entity);
        assert_eq!(a.content, b.content);
        assert_eq!((a.view, b.view), (first.id, second.id));
        assert_eq!(b.position.x - a.position.x, 200.0);
    }
}

#[test]
fn perspective_uses_captured_eye_distance_and_culls_behind_camera() {
    let mapping = ViewMapping3d::from_camera(
        Mat4::from_translation(Vec3::new(20.0, 0.0, 4.0)),
        directx::perspective_infinite_reverse(1.0, 2.0, 0.1),
    )
    .unwrap();
    let mut app = app_with_view(mapping);
    for z in [5.0, -1.0, 0.0] {
        app.world_mut().unwrap().spawn((
            GlobalTransform3d::from_transform(Transform3d::from_xyz(19.0, 0.0, z)),
            WorldLabel {
                offset: Vec3::X,
                max_distance: 4.0,
                ..WorldLabel::new("target")
            },
        ));
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let hud = app.world().resource::<ProjectedWorldHud>();
    assert_eq!(hud.items().len(), 1);
    assert!(
        hud.items()[0]
            .position
            .abs_diff_eq(Vec2::new(110.0, 70.0), 1e-4)
    );
}

#[test]
fn floating_text_moves_fades_and_expires_without_despawning_host() {
    let mut app = app_with_view(mapping_2d());
    let host = app
        .world_mut()
        .unwrap()
        .spawn((
            GlobalTransform2d::IDENTITY,
            FloatingText {
                velocity: Vec3::Y * 10.0,
                lifetime_secs: 0.1,
                ..FloatingText::new("+5")
            },
        ))
        .id();
    app.update_with_delta(Duration::from_millis(50)).unwrap();
    let hud = app.world().resource::<ProjectedWorldHud>();
    let item = &hud.items()[0];
    assert!(item.position.abs_diff_eq(Vec2::new(110.0, 65.0), 1e-4));
    assert!(
        matches!(&item.content, WorldHudContent::FloatingText { color,.. } if (color.a-0.5).abs() < 1e-5)
    );
    app.update_with_delta(Duration::from_millis(50)).unwrap();
    assert!(app.world().get::<FloatingText>(host).is_none());
    assert!(app.world().get::<GlobalTransform2d>(host).is_some());
    assert!(
        app.world()
            .resource::<ProjectedWorldHud>()
            .items()
            .is_empty()
    );
}

#[test]
fn health_fraction_is_finite_and_bounded() {
    for (value, expected) in [
        (f32::NAN, 0.0),
        (-0.2, 0.0),
        (0.6, 0.6),
        (f32::INFINITY, 1.0),
    ] {
        assert_eq!(
            WorldBar {
                value,
                ..WorldBar::health()
            }
            .fraction(),
            expected
        );
    }
}

#[test]
fn canvas_maps_center_and_clamps_to_letterboxed_window_points() {
    use nara_render_core::{CapturedRenderTime, RenderImageTargets, WorldCanvas};
    use nara_window::{Window, WindowResolution};

    for dpi in [1.0, 2.0] {
        let mut app = app_with_view(mapping_2d());
        let world = app.world_mut().unwrap();
        let mut resolution = WindowResolution::new(1280, 800);
        resolution.scale_factor = dpi;
        world.spawn(Window {
            resolution,
            ..Default::default()
        });
        let time = CapturedRenderTime::new(
            *world.resource(),
            *world.resource(),
            *world.resource(),
            *world.resource(),
        );
        let mut views = world.resource_mut::<ExtractedViews>();
        let mut view = views.as_slice()[0];
        view.viewport = ViewportRect::new(0, 0, 320, 180).unwrap();
        views.replace(
            &mut vec![view],
            WorldCanvas::new(320, 180),
            &RenderImageTargets::default(),
            time,
        );
        world.spawn((
            GlobalTransform2d::IDENTITY,
            WorldLabel::new("center"),
            WorldBar {
                offset: Vec3::new(30.0, 30.0, 0.0),
                ..WorldBar::health()
            },
        ));
        app.update_with_delta(Duration::ZERO).unwrap();
        let hud = app.world().resource::<ProjectedWorldHud>();
        let scale = dpi as f32;
        assert_eq!(hud.items()[0].position, Vec2::new(640.0, 400.0) / scale);
        assert_eq!(hud.items()[1].position, Vec2::new(1280.0, 40.0) / scale);
        let UiValue::List(rows) = hud.overlay_rows(view.id, scale) else {
            panic!()
        };
        let UiValue::List(fields) = &rows[0] else {
            panic!()
        };
        assert_eq!(fields[3].as_f64(), Some(400.0 / dpi));
    }
}

#[test]
fn static_frames_reuse_fret_rows_without_marking_the_hud_changed() {
    use nara_ecs::DetectChanges;
    use std::sync::Arc;

    let mut app = app_with_view(mapping_2d());
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((GlobalTransform2d::IDENTITY, WorldLabel::new("static")))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let sample = |app: &App, scale| {
        let hud = app.world().resource_ref::<ProjectedWorldHud>();
        let UiValue::List(rows) = hud.overlay_rows(hud.items()[0].view, scale) else {
            panic!()
        };
        (hud.last_changed(), rows)
    };
    let (tick, first) = sample(&app, 1.0);
    app.update_with_delta(Duration::ZERO).unwrap();
    let (next, second) = sample(&app, 1.0);
    assert_eq!(tick, next);
    assert!(Arc::ptr_eq(&first, &second));
    let (_, scaled) = sample(&app, 2.0);
    assert!(!Arc::ptr_eq(&first, &scaled));
    app.world_mut()
        .unwrap()
        .get_mut::<WorldLabel>(entity)
        .unwrap()
        .text = "changed".into();
    app.update_with_delta(Duration::ZERO).unwrap();
    let (changed, fresh) = sample(&app, 2.0);
    assert_ne!(tick, changed);
    assert!(!Arc::ptr_eq(&scaled, &fresh));
}
