use super::*;
use nara_ui::core::layout::ViewportMetrics;

fn panel() -> UiSurfaceMode {
    UiSurfaceMode::WorldSpace3d {
        transform: Mat4::IDENTITY,
        size_meters: Vec2::ONE,
        resolution: nara_ui::Extent2d::new(256, 256).unwrap(),
        double_sided: false,
        depth_test: true,
    }
}

#[test]
fn world_panels_reject_hud_bindings_before_registration() {
    use nara_app::PluginError;
    let mut app = app_with_view(mapping_2d());
    let camera = app.world().resource::<ExtractedViews>().as_slice()[0].camera_entity;
    for binding in [
        UiBinding::world_hud("items"),
        UiBinding::world_hud_for_camera("items", camera),
    ] {
        let result = UiMount::world(
            document(),
            Mat4::IDENTITY,
            Vec2::ONE,
            nara_ui::Extent2d::new(256, 256).unwrap(),
        )
        .with_binding(binding)
        .mount(&mut app);
        assert!(
            matches!(result, Err(PluginError::SetupFailed {message,..}) if message.contains("WorldSpace3d"))
        );
    }
    let reserved = UiMount::new(document(), panel());
    app.bind_world_hud(reserved.id(), "items").unwrap();
    assert!(reserved.mount(&mut app).is_err());
    assert!(ids(&app).is_empty());
    let panel = UiMount::new(document(), panel());
    let id = panel.mount(&mut app).unwrap();
    assert!(app.bind_world_hud(id, "items").is_err());
    assert!(app.bind_world_hud_for_camera(id, "items", camera).is_err());
    app.world_mut().unwrap().non_send_mut::<Ui>().set_surface(
        id,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    app.bind_world_hud(id, "items").unwrap();
}

#[test]
fn moving_a_bound_document_to_a_panel_clears_once_and_releases_the_target() {
    let mut app = app_with_view(mapping_2d());
    let id = UiMount::screen(document())
        .with_binding(UiBinding::world_hud("items"))
        .mount(&mut app)
        .unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((GlobalTransform::IDENTITY, WorldLabel::new("Scout")))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(rows(&app, id).len(), 1);
    app.world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .set_surface(id, panel());
    app.step_fixed(Duration::from_millis(16)).unwrap();
    assert_eq!(ids(&app).len(), 2);
    let empty = rows(&app, id);
    assert!(empty.is_empty());
    app.world_mut()
        .unwrap()
        .get_mut::<WorldLabel>(entity)
        .unwrap()
        .text = "Changed".into();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(Arc::ptr_eq(&empty, &rows(&app, id)));
    app.world_mut().unwrap().non_send_mut::<Ui>().set_surface(
        id,
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    );
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(ids(&app), [id]);
    assert_eq!(fields(&rows(&app, id)[0])[4].as_str(), Some("Changed"));
}

#[test]
fn decorative_markers_are_absent_from_game_snapshots_and_diagnostics() {
    let mut app = app_with_view(mapping_2d());
    let mut game = UiDocument::from_fretb(
        include_bytes!("../../../fixtures/simple.fretb"),
        "PanelButton",
    )
    .unwrap();
    game.prepare(ViewportMetrics::new([320., 200.]), 1., 0.)
        .unwrap();
    let game_id = UiMount::screen(game).mount(&mut app).unwrap();
    for text in ["+1", "+2"] {
        app.world_mut()
            .unwrap()
            .spawn((GlobalTransform::IDENTITY, FloatingText::new(text)));
    }
    #[cfg(feature = "a11y")]
    app.world_mut()
        .unwrap()
        .resource_mut::<nara_window::WindowAccessibilityState>()
        .set_active(WindowId::PRIMARY, true);
    app.update_with_delta(Duration::ZERO).unwrap();
    let stock = ids(&app).into_iter().find(|&id| id != game_id).unwrap();
    assert_eq!(rows(&app, stock).len(), 2);
    app.world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .document_mut(stock)
        .unwrap()
        .prepare(ViewportMetrics::new([320., 200.]), 1., 0.)
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    for snapshot in [
        ui.causal_snapshot(),
        app.world().resource::<nara_ui::UiCausalState>().snapshot(),
    ] {
        assert_eq!(snapshot.surface_id, Some(game_id.raw()));
        assert_eq!(snapshot.surfaces_total, 1);
        assert_eq!(snapshot.surfaces.len(), 1);
    }
    #[cfg(feature = "ui-inspect")]
    {
        let report = nara_ui::inspect_all_surfaces(ui, 512);
        let summary = nara_ui::observe_ui_summary(ui);
        assert_eq!(report.surfaces.len(), 1);
        assert_eq!(summary.surfaces.len(), 1);
        assert_eq!(report.total_overlaps, 0);
        assert_eq!(summary.overlap_count, 0);
    }
    #[cfg(feature = "a11y")]
    {
        let updates = app.world().resource::<nara_ui::UiAccessibilityUpdates>();
        assert_eq!(updates.projected_documents, 1);
        assert!(updates.updates.is_empty());
    }
    app.world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .unmount(game_id);
    assert!(!app.world().non_send::<Ui>().causal_snapshot().available);
}

#[test]
fn changed_window_keeps_other_target_rows_and_subview_keys_stable() {
    let mut app = app_with_view(mapping_2d());
    let (_, entity) = split(&mut app);
    let target = RenderTarget::Window(WindowId::new(8));
    let world = app.world_mut().unwrap();
    let mut views = world.resource_mut::<ExtractedViews>();
    let first = views.as_slice()[0];
    views.push(ExtractedView {
        id: first.id.subview(2),
        target,
        view_layers: RenderLayers::layer(1).into(),
        ..first
    });
    world.spawn((
        GlobalTransform::IDENTITY,
        WorldLabel::new("Other"),
        RenderLayers::layer(1),
    ));
    let sample = |app: &App, target| {
        let hud = app.world().resource::<ProjectedWorldHud>();
        let UiValue::List(rows) = hud.overlay_rows_for_target(target, Some(WindowId::new(7)))
        else {
            panic!()
        };
        rows
    };
    app.update_with_delta(Duration::ZERO).unwrap();
    let shared = sample(&app, RenderTarget::PrimaryWindow);
    let other = sample(&app, target);
    assert_eq!((shared.len(), other.len()), (2, 1));
    let key = |row: &UiValue| fields(row)[0].as_str().unwrap().to_string();
    assert_ne!(key(&shared[0]), key(&shared[1]));
    assert!(key(&shared[0]).len() < 32);
    app.world_mut()
        .unwrap()
        .get_mut::<WorldLabel>(entity)
        .unwrap()
        .text = "Updated".into();
    app.update_with_delta(Duration::ZERO).unwrap();
    let updated = sample(&app, RenderTarget::PrimaryWindow);
    assert!(!Arc::ptr_eq(&shared, &updated));
    assert_eq!(key(&updated[1]), key(&shared[1]));
    assert!(Arc::ptr_eq(&other, &sample(&app, target)));
}

#[test]
fn external_binding_set_writers_observe_hud_sync_without_private_ordering() {
    let mut app = app_with_view(mapping_2d());
    let id = UiMount::screen(document())
        .with_binding(UiBinding::world_hud("items"))
        .mount(&mut app)
        .unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((GlobalTransform::IDENTITY, WorldLabel::new("A")))
        .id();
    let external = move |mut ui: nara_ecs::NonSendMut<Ui>, labels: Query<&WorldLabel>| {
        let mut doc = ui.document_mut(id).unwrap();
        let store = doc.data_mut();
        let path = store.path("items");
        let Some(UiValue::List(values)) = store.get(path) else {
            panic!("missing projected rows")
        };
        assert_eq!(
            fields(&values[0])[4].as_str(),
            Some(labels.get(entity).unwrap().text.as_ref())
        );
    };
    let strict = || ScheduleBuildSettings {
        ambiguity_detection: LogLevel::Error,
        ..Default::default()
    };
    app.add_systems(CoreStage::Extract, external.in_set(UiBindingSet))
        .unwrap();
    app.add_systems(
        FrameCleanup,
        external
            .in_set(UiBindingSet)
            .in_set(nara_app::FrameCleanupSet::Prepare),
    )
    .unwrap();
    app.set_schedule_build_settings(CoreStage::Extract, strict())
        .unwrap();
    app.set_schedule_build_settings(FrameCleanup, strict())
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<WorldLabel>(entity)
        .unwrap()
        .text = "B".into();
    app.step_fixed(Duration::from_millis(16)).unwrap();
}

#[test]
fn removing_a_sibling_view_does_not_republish_or_reject_camera_rows() {
    use nara_ecs::bevy_ecs::message::Messages;
    use nara_ui::binding::UiProjectionRejection;

    let mut app = app_with_view(mapping_2d());
    let (camera, _) = split(&mut app);
    let id = UiMount::screen(document())
        .with_binding(UiBinding::world_hud_for_camera("items", camera))
        .mount(&mut app)
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let previous = rows(&app, id);
    assert_eq!(previous.len(), 1);
    {
        let mut views = app.world_mut().unwrap().resource_mut::<ExtractedViews>();
        let second = views.as_slice()[1];
        views.clear();
        views.push(second);
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<ProjectedWorldHud>().items().len(), 1);
    assert!(Arc::ptr_eq(&previous, &rows(&app, id)));
    assert!(
        app.world()
            .resource::<Messages<UiProjectionRejection>>()
            .is_empty()
    );
}
