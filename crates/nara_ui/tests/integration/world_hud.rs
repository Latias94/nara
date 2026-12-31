use std::time::Duration;

use nara_app::{App, CoreStage, FrameCleanup};
use nara_asset::AssetPlugin;
use nara_core::{Affine2, Mat3, Mat4, Vec2, Vec3, camera::rh::proj::directx};
use nara_ecs::{
    Commands, Entity, IntoScheduleConfigs, Query, Res, ResMut, World,
    bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings},
};
use nara_input::InputPlugin;
use nara_render_core::{
    ExtractedView, ExtractedViews, RenderPlugin, RenderTarget, RenderViewId, ViewDimension,
    ViewMapping, ViewMapping2d, ViewMapping3d, ViewportRect,
    view::{AdditionalViews, RenderExtractSet, ViewEntityTransform2d},
};
use nara_scene::spatial::{
    FloatingOrigin3d, FloatingOriginSettings3d, GlobalTransform, InheritedVisibility,
    RenderOrder2d, SpatialConsumerSet, SpatialExtractSet, SpatialPlugin, Transform,
    WorldOriginOffset3d,
};
use nara_ui::{
    FloatingText, ProjectedWorldHud, RenderLayers, UiPlugin, UiValue, WorldBar, WorldHudContent,
    WorldLabel, binding::UiBindingSet,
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
        nara_core::RenderLayerMask::DEFAULT,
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
fn world_hud_3d_resolves_directed_anchor_and_restores_canonical_fallback() {
    use nara_core::Affine3A;
    use nara_render_data::CameraPresentationPoses;
    let mapping = ViewMapping3d::from_camera(
        Mat4::from_translation(Vec3::X * 20.0),
        directx::perspective_infinite_reverse(1.0, 2.0, 0.1),
    )
    .unwrap();
    let mut app = app_with_view(mapping);
    let world = app.world_mut().unwrap();
    let host = world
        .spawn((
            GlobalTransform::from_transform(Transform::from_xyz(100.0, 0.0, -3.0)),
            WorldLabel {
                offset: Vec3::ZERO,
                ..WorldLabel::new("directed")
            },
        ))
        .id();
    let mut poses = CameraPresentationPoses::default();
    poses.insert_pose(host, Affine3A::from_translation(Vec3::new(20.0, 0.0, -3.0)));
    world.insert_resource(poses);
    app.update_with_delta(Duration::ZERO).unwrap();
    let items = app.world().resource::<ProjectedWorldHud>().items();
    assert_eq!(items.len(), 1);
    assert!(
        items[0]
            .position
            .abs_diff_eq(Vec2::new(110.0, 70.0), 1.0e-4)
    );
    app.world_mut()
        .unwrap()
        .resource_mut::<CameraPresentationPoses>()
        .clear_poses();
    app.update_with_delta(Duration::ZERO).unwrap();
    let items = app.world().resource::<ProjectedWorldHud>().items();
    assert_eq!(items.len(), 1);
    assert!(
        items[0]
            .position
            .abs_diff_eq(Vec2::new(210.0, 70.0), 1.0e-4)
    );
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(host)
            .unwrap()
            .translation()
            .x,
        100.0
    );
}

#[test]
fn two_dimensional_batch_clamps_anchors_filters_visibility_and_clears_stale_rows() {
    let mut app = app_with_view(mapping_2d());
    let world = app.world_mut().unwrap();
    // The live camera has already moved to the next frame's mask.
    let camera = world.resource::<ExtractedViews>().as_slice()[0].camera_entity;
    world
        .entity_mut(camera)
        .insert(nara_render_data::Camera::flat_2d().with_render_layers(RenderLayers::layer(1)));
    let mut label = WorldLabel::new("Name");
    label.offset = Vec3::new(1.0, 2.0, 0.0);
    label.max_distance = 4.0;
    let mut bar = WorldBar::health();
    bar.value = 1.5;
    bar.offset = Vec3::new(20.0, -30.0, 0.0);
    let host = world
        .spawn((
            GlobalTransform::from_transform(Transform::from_xyz(1.0, 1.0, 50.0)),
            RenderOrder2d {
                sub_order: 100.0,
                ..Default::default()
            },
            label,
            bar,
        ))
        .id();
    world.spawn((
        GlobalTransform::IDENTITY,
        WorldLabel::new("hidden"),
        InheritedVisibility::HIDDEN,
    ));
    world.spawn((
        GlobalTransform::IDENTITY,
        WorldLabel::new("layer"),
        RenderLayers::layer(1),
    ));
    world.spawn((
        GlobalTransform::IDENTITY,
        WorldLabel {
            visible: false,
            ..WorldLabel::new("off")
        },
    ));
    world.spawn((
        GlobalTransform::IDENTITY,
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
        let mut host = world.spawn((GlobalTransform::IDENTITY, WorldLabel::new("Name")));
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
            GlobalTransform::from_transform(Transform::from_xyz(19.0, 0.0, z)),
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
            GlobalTransform::IDENTITY,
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
    assert!(app.world().get::<GlobalTransform>(host).is_some());
    assert!(
        app.world()
            .resource::<ProjectedWorldHud>()
            .items()
            .is_empty()
    );
}

#[test]
fn mixed_views_publish_hud_from_late_spatial_changes_before_bindings() {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        InputPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        UiPlugin,
    ))
    .unwrap();
    for stage in [CoreStage::PostUpdate, CoreStage::Extract] {
        app.set_schedule_build_settings(
            stage,
            ScheduleBuildSettings {
                ambiguity_detection: LogLevel::Error,
                ..Default::default()
            },
        )
        .unwrap();
    }
    app.set_schedule_build_settings(
        FrameCleanup,
        ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        },
    )
    .unwrap();
    let camera = app.world_mut().unwrap().spawn_empty().id();
    app.init_resource::<ExtractedViews>().unwrap();
    let perspective = ViewMapping3d::from_camera(
        Mat4::IDENTITY,
        directx::perspective_infinite_reverse(std::f32::consts::FRAC_PI_2, 2.0, 0.1),
    )
    .unwrap();
    let views = [
        ViewMapping::from(mapping_2d()),
        ViewMapping::from(perspective),
    ]
    .map(|mapping| {
        ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            nara_core::RenderLayerMask::DEFAULT,
            RenderTarget::PrimaryWindow,
            ViewportRect::new(10, 20, 200, 100).unwrap(),
            mapping,
            i32::from(matches!(mapping, ViewMapping::ThreeD(_))),
            Some(nara_core::Color::BLACK),
        )
    });
    app.add_systems(
        CoreStage::PostUpdate,
        (|mut commands: Commands| {
            commands.spawn((
                Transform::from_xyz(0.0, 0.0, -1.0),
                FloatingText {
                    velocity: Vec3::Y * 10.0,
                    ..FloatingText::new("+5")
                },
            ));
        })
        .in_set(SpatialConsumerSet::VirtualParticles),
    )
    .unwrap();
    app.add_systems(
        CoreStage::Extract,
        (move |mut additional: ResMut<AdditionalViews>| {
            for (dimension, view) in [ViewDimension::TwoD, ViewDimension::ThreeD]
                .into_iter()
                .zip(views)
            {
                additional
                    .capture(dimension, |output| {
                        output.push(view);
                        Ok::<_, std::convert::Infallible>(())
                    })
                    .unwrap();
            }
        })
        .in_set(RenderExtractSet::AdditionalViews),
    )
    .unwrap();
    app.add_systems(
        CoreStage::Extract,
        (move |hud: Res<ProjectedWorldHud>| {
            let items = hud.items();
            assert_eq!(items.len(), 2);
            assert_eq!(items[0].entity, items[1].entity);
            for ((item, view), y) in items.iter().zip(views).zip([65.0, 45.0]) {
                assert_eq!(item.view, view.id);
                assert_eq!(hud.items_for_view(view.id), std::slice::from_ref(item));
                assert!(item.position.abs_diff_eq(Vec2::new(110.0, y), 1e-4));
            }
        })
        .in_set(UiBindingSet),
    )
    .unwrap();
    for stage in [CoreStage::PostUpdate, CoreStage::Extract] {
        let report = app.inspect_schedule(stage).unwrap();
        assert!(report.ambiguities.is_empty(), "{report:#?}");
    }
    let report = app.inspect_schedule(FrameCleanup).unwrap();
    assert!(report.ambiguities.is_empty(), "{report:#?}");
    app.update_with_delta(Duration::from_millis(50)).unwrap();
}

#[test]
fn orthographic_distance_culling_uses_only_the_captured_finite_eye() {
    let projection = directx::orthographic(-2.0, 2.0, -2.0, 2.0, 10.0, 0.1);
    for captured in [true, false] {
        let mapping = if captured {
            ViewMapping3d::from_camera(Mat4::IDENTITY, projection)
        } else {
            ViewMapping3d::new(projection)
        }
        .unwrap();
        let mut app = app_with_view(mapping);
        let camera = app.world().resource::<ExtractedViews>().as_slice()[0].camera_entity;
        let host = app
            .world_mut()
            .unwrap()
            .spawn((
                GlobalTransform::from_transform(Transform::from_xyz(0.0, 0.0, -1.0)),
                WorldLabel {
                    max_distance: 2.0,
                    ..WorldLabel::new("near")
                },
                WorldBar {
                    max_distance: 2.0,
                    ..WorldBar::health()
                },
            ))
            .id();
        for position in [Vec3::X * 100.0, Vec3::new(f32::NAN, 0.0, 0.0)] {
            app.world_mut()
                .unwrap()
                .entity_mut(camera)
                .insert(GlobalTransform::from_transform(
                    Transform::from_translation(position),
                ));
            app.update_with_delta(Duration::ZERO).unwrap();
            let hud = app.world().resource::<ProjectedWorldHud>();
            assert_eq!(hud.items().len(), if captured { 2 } else { 0 });
            assert!(hud.items().iter().all(|item| item.entity == host
                && item.position.abs_diff_eq(Vec2::new(110.0, 70.0), 1e-4)));
        }
        app.world_mut()
            .unwrap()
            .get_mut::<WorldLabel>(host)
            .unwrap()
            .max_distance = f32::INFINITY;
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(
            app.world().resource::<ProjectedWorldHud>().items().len(),
            if captured { 2 } else { 1 }
        );
    }
}

#[test]
fn hud_uses_per_view_parallax_anchors_across_rebases_with_world_unit_offsets() {
    use nara_render_data::ParallaxLayer2d;

    fn resolve_root(world: &World, entity: Entity, view: &ExtractedView) -> Option<Affine2> {
        let layer = world.get::<ParallaxLayer2d>(entity)?;
        let global = world.get::<GlobalTransform>(entity)?;
        let center = view.mapping_2d()?.clip_to_world(Vec2::ZERO).as_dvec2();
        let offset = world.resource::<WorldOriginOffset3d>().accumulated_offset;
        let origin = Vec2::new(offset[0] as f32, offset[1] as f32).as_dvec2();
        let presented =
            layer.offset.as_dvec2() - origin + (center + origin) * layer.factor.as_dvec2();
        let (_, right, up, _) = global.affine_2d_axes();
        Some(Affine2::from_cols(right, up, presented.as_vec2()))
    }

    let mut app = app_with_view(mapping_2d());
    app.add_plugins(SpatialPlugin).unwrap();
    app.insert_resource(ViewEntityTransform2d(resolve_root))
        .unwrap();
    app.insert_resource(FloatingOriginSettings3d {
        rebase_threshold: 100.0,
        ..Default::default()
    })
    .unwrap();
    let world = app.world_mut().unwrap();
    let anchor = world.spawn((FloatingOrigin3d, Transform::IDENTITY)).id();
    let cameras = [Vec2::new(2.0, 0.0), Vec2::new(-4.0, 3.0)].map(|center| {
        world
            .spawn(Transform::from_translation(center.extend(0.0)))
            .id()
    });
    let first = world.resource::<ExtractedViews>().as_slice()[0];
    let views = cameras
        .into_iter()
        .enumerate()
        .map(|(index, camera_entity)| ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity,
            viewport: ViewportRect::new(10 + index as u32 * 200, 20, 200, 100).unwrap(),
            ..first
        })
        .collect::<Vec<_>>();
    {
        let mut extracted = world.resource_mut::<ExtractedViews>();
        extracted.clear();
        for view in views {
            extracted.push(view);
        }
    }
    let layer = ParallaxLayer2d {
        factor: Vec2::new(1.0, 0.5),
        offset: Vec2::new(0.25, -0.5),
    };
    let label_offset = Vec3::new(1.0, 2.0, 100.0);
    let bar_offset = Vec3::new(-1.0, 0.5, -100.0);
    let velocity = Vec3::new(2.0, -2.0, 7.0);
    let elapsed = 0.25;
    let host = world
        .spawn((
            Transform::from_scale(Vec3::new(3.0, -2.0, 1.0)).with_rotation_z(0.6),
            layer,
            WorldLabel {
                offset: label_offset,
                ..WorldLabel::new("parallax")
            },
            WorldBar {
                offset: bar_offset,
                ..WorldBar::health()
            },
            FloatingText {
                velocity,
                elapsed_secs: elapsed,
                ..FloatingText::new("+5")
            },
        ))
        .id();
    world.spawn((
        Transform::IDENTITY,
        WorldLabel::new("resolver returned none"),
    ));
    world.spawn((
        Transform::IDENTITY,
        ParallaxLayer2d {
            offset: Vec2::splat(f32::NAN),
            ..layer
        },
        WorldLabel::new("invalid resolver pose"),
    ));
    app.add_systems(
        CoreStage::Extract,
        (|cameras: Query<&GlobalTransform>, mut views: ResMut<ExtractedViews>| {
            let updated = views
                .as_slice()
                .iter()
                .map(|view| ExtractedView {
                    mapping: ViewMapping2d::from_orthographic_half_extents(
                        Mat3::from_translation(
                            cameras
                                .get(view.camera_entity)
                                .unwrap()
                                .translation()
                                .truncate(),
                        ),
                        Vec2::new(10.0, 5.0),
                    )
                    .unwrap()
                    .into(),
                    ..*view
                })
                .collect::<Vec<_>>();
            views.clear();
            for view in updated {
                views.push(view);
            }
        })
        .in_set(SpatialExtractSet::FlatViews),
    )
    .unwrap();
    let mut initial = Vec::new();
    for generation in 0..3 {
        if generation > 0 {
            app.world_mut()
                .unwrap()
                .get_mut::<Transform>(anchor)
                .unwrap()
                .translation = Vec3::new(1024.0, -512.0, 0.0);
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        assert_eq!(
            world.resource::<WorldOriginOffset3d>().generation,
            generation
        );
        let items = world.resource::<ProjectedWorldHud>().items();
        assert_eq!(items.len(), 6);
        for (view_items, view) in items
            .as_chunks::<3>()
            .0
            .iter()
            .zip(world.resource::<ExtractedViews>().as_slice())
        {
            let position = resolve_root(world, host, view).unwrap().translation;
            for (item, offset) in
                view_items
                    .iter()
                    .zip([label_offset, bar_offset, velocity * elapsed])
            {
                assert_eq!((item.entity, item.view), (host, view.id));
                assert!(
                    item.position.abs_diff_eq(
                        view.world_to_viewport(position + offset.truncate())
                            .unwrap(),
                        1e-3
                    )
                );
            }
        }
        let positions = items.iter().map(|item| item.position).collect::<Vec<_>>();
        if generation == 0 {
            initial = positions;
        } else {
            assert!(
                positions
                    .iter()
                    .zip(&initial)
                    .all(|(current, initial)| current.abs_diff_eq(*initial, 2e-3)),
                "generation {generation}: {positions:?} != {initial:?}; origin {:?}",
                world.resource::<WorldOriginOffset3d>()
            );
        }
        let floating = world.get::<FloatingText>(host).unwrap();
        assert_eq!(floating.elapsed_secs, elapsed);
        assert_eq!(floating.velocity, velocity);
    }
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
            GlobalTransform::IDENTITY,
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
        let UiValue::List(target) = hud.overlay_rows_for_target(view.target, None) else {
            panic!()
        };
        let UiValue::List(bar) = &target[1] else {
            panic!()
        };
        assert_eq!(bar[2].as_f64(), Some(1280.0 / dpi));
        assert_eq!(bar[3].as_f64(), Some(40.0 / dpi));
        assert_eq!(bar[7].as_f64(), Some(72.0 / dpi));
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
        .spawn((GlobalTransform::IDENTITY, WorldLabel::new("static")))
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

mod overlays {
    use super::*;
    use nara_core::WindowId;
    use nara_render_core::RenderImage2d;
    use nara_ui::{
        UiBindingDiagnostics,
        prelude::{
            Ui, UiBinding, UiBindingAppExt, UiDocument, UiId, UiMount, UiSurfaceMode,
            WorldHudOverlayConfig, WorldHudOverlayMode,
        },
    };
    use nara_window::{PrimaryWindowId, Window, WindowResolution};
    use std::sync::Arc;

    mod lifecycle;

    fn document() -> UiDocument {
        UiDocument::from_fretb(include_bytes!("../../src/world_hud.fretb"), "WorldHud").unwrap()
    }

    fn ids(app: &App) -> Vec<UiId> {
        app.world().non_send::<Ui>().surface_ids()
    }

    fn rows(app: &App, id: UiId) -> Arc<[UiValue]> {
        let doc = app.world().non_send::<Ui>().document(id).unwrap();
        let data = doc.data();
        let UiValue::List(rows) = data.get(data.find_path("items").unwrap()).unwrap() else {
            panic!("expected HUD list")
        };
        rows.clone()
    }

    fn fields(row: &UiValue) -> &[UiValue] {
        let UiValue::List(fields) = row else {
            panic!("expected positional row")
        };
        assert_eq!(fields.len(), 11);
        fields
    }

    #[test]
    fn stock_surfaces_follow_live_targets_config_and_exact_steps() {
        let mut app = app_with_view(mapping_2d());
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(ids(&app).is_empty());
        assert_eq!(app.world().resource::<ProjectedWorldHud>().generation(), 0);
        let world = app.world_mut().unwrap();
        let entity = world
            .spawn((GlobalTransform::IDENTITY, WorldLabel::new("Scout")))
            .id();
        app.update_with_delta(Duration::ZERO).unwrap();
        let [id] = ids(&app)[..] else { panic!() };
        assert_eq!(app.world().non_send::<Ui>().overlay_z_order(id), -10_000);
        assert!(
            app.world()
                .resource::<UiBindingDiagnostics>()
                .entries
                .is_empty()
        );
        let first = rows(&app, id);
        assert_eq!(fields(&first[0])[4].as_str(), Some("Scout"));
        app.world_mut()
            .unwrap()
            .resource_mut::<WorldHudOverlayConfig>()
            .order = -24;
        app.step_fixed(Duration::from_millis(16)).unwrap();
        assert_eq!(app.world().non_send::<Ui>().overlay_z_order(id), -24);
        assert_eq!(app.world().resource::<ProjectedWorldHud>().generation(), 1);
        assert!(Arc::ptr_eq(&first, &rows(&app, id)));
        app.world_mut()
            .unwrap()
            .resource_mut::<WorldHudOverlayConfig>()
            .mode = WorldHudOverlayMode::Disabled;
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(ids(&app).is_empty());
        app.world_mut()
            .unwrap()
            .resource_mut::<WorldHudOverlayConfig>()
            .mode = WorldHudOverlayMode::Auto;
        app.step_fixed(Duration::from_millis(16)).unwrap();
        assert_eq!(ids(&app).len(), 1);
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .remove::<WorldLabel>();
        app.step_fixed(Duration::from_millis(16)).unwrap();
        assert!(ids(&app).is_empty());
        assert_eq!(app.world().resource::<ProjectedWorldHud>().generation(), 2);
    }

    #[test]
    fn first_extract_and_dpi_changes_use_live_points_before_document_preparation() {
        let mut app = app_with_view(mapping_2d());
        let world = app.world_mut().unwrap();
        let window = world
            .spawn(Window {
                resolution: WindowResolution::new(640, 400),
                ..Default::default()
            })
            .id();
        assert_eq!(FloatingText::new("+5").font_size, 16.0);
        world.spawn((
            GlobalTransform::IDENTITY,
            WorldLabel::new("Scout"),
            WorldBar::health(),
            FloatingText {
                font_size: 30.0,
                ..FloatingText::new("+5")
            },
        ));
        for dpi in [2.0, 1.25, 1.0] {
            app.world_mut()
                .unwrap()
                .get_mut::<Window>(window)
                .unwrap()
                .resolution
                .scale_factor = dpi;
            app.update_with_delta(Duration::ZERO).unwrap();
            let [id] = ids(&app)[..] else { panic!() };
            let list = rows(&app, id);
            assert_eq!(list.len(), 3);
            for row in list.iter() {
                assert_eq!(fields(row)[2].as_f64(), Some(110.0 / dpi));
                assert_eq!(fields(row)[3].as_f64(), Some(70.0 / dpi));
            }
            assert_eq!(fields(&list[0])[6].as_f64(), Some(16.0 / dpi));
            assert_eq!(fields(&list[1])[7].as_f64(), Some(72.0 / dpi));
            assert_eq!(fields(&list[1])[8].as_f64(), Some(6.0 / dpi));
            assert_eq!(fields(&list[2])[6].as_f64(), Some(30.0 / dpi));
            let hud = app.world().resource::<ProjectedWorldHud>();
            assert!(matches!(
                hud.items()[2].content,
                WorldHudContent::FloatingText {
                    font_size: 30.0,
                    ..
                }
            ));
        }
    }

    #[test]
    fn stock_markers_keep_screen_coordinates_and_center_text_in_rtl() {
        use nara_ui::core::layout::ViewportMetrics;
        let mut app = app_with_view(mapping_2d());
        let world = app.world_mut().unwrap();
        let mut resolution = WindowResolution::new(640, 400);
        resolution.scale_factor = 2.0;
        world.spawn(Window {
            resolution,
            ..Default::default()
        });
        world.spawn((
            GlobalTransform::IDENTITY,
            WorldBar {
                value: 0.25,
                ..WorldBar::health()
            },
            WorldLabel::new("HHH\nH"),
            FloatingText::new("888\n8"),
        ));
        app.update_with_delta(Duration::ZERO).unwrap();
        let id = ids(&app)[0];
        let mut ui = app.world_mut().unwrap().non_send_mut::<Ui>();
        let mut doc = ui.document_mut(id).unwrap();
        doc.set_language_profile(nara_ui::UiLanguageProfile::new("ar"))
            .unwrap();
        assert_eq!(
            doc.language_profile().unwrap().resolved_direction(),
            nara_ui::UiTextDirection::Rtl
        );
        doc.prepare(ViewportMetrics::new([320., 200.]), 2., 0.)
            .unwrap();
        let tree = doc.tree();
        let mut nodes = vec![doc.root()];
        let mut bounds = Vec::new();
        let mut texts = 0;
        while let Some(node) = nodes.pop() {
            nodes.extend_from_slice(tree.children(node));
            bounds.extend(tree.bounds(node));
            if tree
                .text_content(node)
                .is_some_and(|text| text.as_str().contains('\n'))
            {
                let rect = tree.bounds(node).unwrap();
                assert!((rect.x + rect.width / 2. - 55.).abs() < 0.51, "{rect:?}");
                texts += 1;
            }
        }
        assert_eq!(texts, 2);
        // In each marker the lone glyph must align with the middle glyph above it.
        let glyphs = doc.draw_list().glyphs();
        assert_eq!(glyphs.len(), 8, "{glyphs:?}");
        for marker in glyphs.as_chunks::<4>().0 {
            assert!(
                marker[3].y > marker[1].y && (marker[3].x - marker[1].x).abs() < 0.51,
                "{marker:?}"
            );
        }
        // The quarter fill starts on the left, regardless of the locale.
        assert!(
            bounds
                .iter()
                .any(|r| (r.x - 37.).abs() < 0.51 && r.width == 9. && r.height == 3.),
            "{bounds:?}"
        );
        assert!(
            bounds.iter().any(|r| (r.x - 37.).abs() < 0.51
                && (r.y - 33.5).abs() < 0.51
                && r.width == 36.
                && r.height == 3.),
            "{bounds:?}"
        );
    }

    fn split(app: &mut App) -> (Entity, Entity) {
        let world = app.world_mut().unwrap();
        let primary = WindowId::new(7);
        world.insert_resource(PrimaryWindowId(primary));
        let camera = world.spawn_empty().id();
        let entity = world
            .spawn((GlobalTransform::IDENTITY, WorldLabel::new("Scout")))
            .id();
        let mut views = world.resource_mut::<ExtractedViews>();
        let first = views.as_slice()[0];
        views.push(ExtractedView {
            id: first.id.subview(1),
            camera_entity: camera,
            target: RenderTarget::Window(primary),
            viewport: ViewportRect::new(210, 20, 200, 100).unwrap(),
            ..first
        });
        (camera, entity)
    }

    #[test]
    fn shared_window_has_distinct_keys_and_cached_rows_and_image_is_independent() {
        let mut app = app_with_view(mapping_2d());
        split(&mut app);
        let image = RenderImage2d::allocate_handle().unwrap();
        let mut views = app.world_mut().unwrap().resource_mut::<ExtractedViews>();
        let first = views.as_slice()[0];
        views.push(ExtractedView {
            id: first.id.subview(2),
            target: RenderTarget::Image(image),
            ..first
        });
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(ids(&app).len(), 2);
        let ui = app.world().non_send::<Ui>();
        let offscreen = ids(&app)
            .into_iter()
            .find(|&id| ui.surface_mode(id) == Some(UiSurfaceMode::Offscreen(image)))
            .unwrap();
        assert_eq!(rows(&app, offscreen).len(), 1);
        let primary = WindowId::new(7);
        let sample = |app: &App, target| {
            let hud = app.world().resource::<ProjectedWorldHud>();
            let UiValue::List(list) = hud.overlay_rows_for_target(target, Some(primary)) else {
                panic!()
            };
            list
        };
        let list = sample(&app, RenderTarget::PrimaryWindow);
        assert_eq!(list.len(), 2);
        assert_ne!(fields(&list[0])[0], fields(&list[1])[0]);
        assert_eq!(fields(&list[0])[2].as_f64(), Some(110.0));
        assert_eq!(fields(&list[1])[2].as_f64(), Some(310.0));
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(Arc::ptr_eq(
            &list,
            &sample(&app, RenderTarget::Window(primary))
        ));
    }

    #[cfg(feature = "fret-source")]
    #[test]
    fn named_image_binding_leaves_the_window_automatic() {
        let mut app = app_with_view(mapping_2d());
        let image = RenderImage2d::allocate_handle().unwrap();
        let source = include_str!("../../src/world_hud.fret").replace("items", "markers");
        let bytes = nara_ui::compile_fretb(&source).unwrap();
        let doc = UiDocument::from_fretb(&bytes, "WorldHud").unwrap();
        let id = UiMount::new(doc, UiSurfaceMode::Offscreen(image))
            .with_binding(UiBinding::world_hud("markers"))
            .mount(&mut app)
            .unwrap();
        let world = app.world_mut().unwrap();
        world.spawn((GlobalTransform::IDENTITY, WorldLabel::new("Scout")));
        let mut views = world.resource_mut::<ExtractedViews>();
        let first = views.as_slice()[0];
        views.push(ExtractedView {
            id: first.id.subview(1),
            target: RenderTarget::Image(image),
            ..first
        });
        app.update_with_delta(Duration::ZERO).unwrap();
        let ui = app.world().non_send::<Ui>();
        assert_eq!(ids(&app).len(), 2);
        let stock = ids(&app).into_iter().find(|&other| other != id).unwrap();
        assert!(matches!(
            ui.surface_mode(stock),
            Some(UiSurfaceMode::ScreenOverlay { .. })
        ));
        assert_eq!(rows(&app, stock).len(), 1);
        let doc = ui.document(id).unwrap();
        let data = doc.data();
        let Some(UiValue::List(markers)) = data.get(data.find_path("markers").unwrap()) else {
            panic!()
        };
        assert_eq!(markers.len(), 1);
        assert_eq!(fields(&markers[0])[4].as_str(), Some("Scout"));
        assert!(
            app.world()
                .resource::<UiBindingDiagnostics>()
                .entries
                .is_empty()
        );
    }

    #[test]
    fn custom_bindings_claim_only_their_target_and_follow_camera_and_cleanup() {
        for declarative in [false, true] {
            let mut app = app_with_view(mapping_2d());
            let (camera, entity) = split(&mut app);
            let mount = UiMount::screen(document());
            let id = if declarative {
                mount
                    .with_binding(UiBinding::world_hud("items"))
                    .mount(&mut app)
                    .unwrap()
            } else {
                let id = mount.mount(&mut app).unwrap();
                app.bind_world_hud(id, "items").unwrap();
                id
            };
            assert!(app.bind_world_hud(id, "items").is_err());
            let filtered = if declarative {
                UiMount::screen(document())
                    .with_binding(UiBinding::world_hud_for_camera("items", camera))
                    .mount(&mut app)
                    .unwrap()
            } else {
                let id = UiMount::screen(document()).mount(&mut app).unwrap();
                app.bind_world_hud_for_camera(id, "items", camera).unwrap();
                id
            };
            let strict = || ScheduleBuildSettings {
                ambiguity_detection: LogLevel::Error,
                ..Default::default()
            };
            app.set_schedule_build_settings(CoreStage::PostUpdate, strict())
                .unwrap();
            app.set_schedule_build_settings(CoreStage::Extract, strict())
                .unwrap();
            app.set_schedule_build_settings(FrameCleanup, strict())
                .unwrap();
            app.update_with_delta(Duration::ZERO).unwrap();
            assert_eq!(ids(&app), [id, filtered]);
            assert_eq!(rows(&app, id).len(), 2);
            assert_eq!(rows(&app, filtered).len(), 1);
            assert_eq!(fields(&rows(&app, filtered)[0])[2].as_f64(), Some(310.0));
            assert!(
                app.world()
                    .resource::<UiBindingDiagnostics>()
                    .entries
                    .is_empty()
            );
            app.world_mut()
                .unwrap()
                .get_mut::<WorldLabel>(entity)
                .unwrap()
                .text = "Changed".into();
            app.step_fixed(Duration::from_millis(16)).unwrap();
            for surface in [id, filtered] {
                assert_eq!(fields(&rows(&app, surface)[0])[4].as_str(), Some("Changed"));
            }
            app.world_mut().unwrap().non_send_mut::<Ui>().unmount(id);
            app.update_with_delta(Duration::ZERO).unwrap();
            assert_eq!(ids(&app), [filtered]);
            let image = RenderImage2d::allocate_handle().unwrap();
            app.world_mut()
                .unwrap()
                .non_send_mut::<Ui>()
                .set_surface(filtered, UiSurfaceMode::Offscreen(image));
            app.update_with_delta(Duration::ZERO).unwrap();
            assert!(rows(&app, filtered).is_empty());
            assert_eq!(ids(&app).len(), 2);
            app.world_mut().unwrap().non_send_mut::<Ui>().set_surface(
                filtered,
                UiSurfaceMode::ScreenOverlay {
                    target: RenderTarget::PrimaryWindow,
                },
            );
            app.update_with_delta(Duration::ZERO).unwrap();
            assert_eq!(ids(&app), [filtered]);
            app.world_mut().unwrap().despawn(entity);
            app.update_with_delta(Duration::ZERO).unwrap();
            assert!(rows(&app, filtered).is_empty());
        }
    }
}
