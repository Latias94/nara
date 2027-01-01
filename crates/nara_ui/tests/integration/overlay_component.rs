use nara_app::App;
use nara_asset::AssetPlugin;
use nara_ecs::{Component, Resource};
use nara_input::InputPlugin;
use nara_ui::{
    Ui, UiDocument, UiOverlay, UiOverlayError, UiOverlayStatus, UiPlugin, UiValue,
    binding::{UiBindable, UiBindingAppExt},
};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

fn document() -> UiDocument {
    UiDocument::from_fretb(include_bytes!("../fixtures/simple.fretb"), "Hud").unwrap()
}

#[test]
fn overlay_can_register_derived_bindings_before_mounting() {
    #[derive(UiBindable, Resource)]
    struct Readout {
        score: i32,
    }

    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    let overlay = UiOverlay::new(document());
    let id = overlay.id();
    app.world_mut().unwrap().spawn(overlay);
    app.insert_resource(Readout { score: 42 })
        .unwrap()
        .bind_ui_resource::<Readout>(id, "hud")
        .unwrap();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let ui = app.world().non_send::<Ui>();
    let doc = ui.document(id).unwrap();
    let score = doc.data().find_path("hud.score").unwrap();
    assert_eq!(doc.data().get(score), Some(&UiValue::I64(42)));
}

#[test]
fn mixed_binding_sources_are_ordered_in_strict_extract_and_fixed_cleanup() {
    use nara_app::{CoreStage, FrameCleanup};
    use nara_ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings};

    #[derive(UiBindable, Resource)]
    struct Readout {
        score: i32,
    }

    #[derive(UiBindable, Component)]
    struct ComponentReadout {
        score: i32,
    }

    for component_first in [false, true] {
        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            InputPlugin,
            nara_scene::spatial::SpatialPlugin,
            nara_render_core::RenderPlugin::default(),
            UiPlugin,
        ))
        .unwrap();
        let source = app
            .world_mut()
            .unwrap()
            .spawn(ComponentReadout { score: 23 })
            .id();
        app.insert_resource(Readout { score: 42 }).unwrap();
        let mut mounted = Vec::new();
        for _ in 0..2 {
            let overlay = UiOverlay::new(document());
            let id = overlay.id();
            app.world_mut().unwrap().spawn(overlay);
            if component_first {
                app.bind_ui_component::<ComponentReadout>(id, source, "component")
                    .unwrap();
                app.bind_ui_resource::<Readout>(id, "resource").unwrap();
            } else {
                app.bind_ui_resource::<Readout>(id, "resource").unwrap();
                app.bind_ui_component::<ComponentReadout>(id, source, "component")
                    .unwrap();
            }
            mounted.push(id);
        }
        let strict = || ScheduleBuildSettings {
            ambiguity_detection: LogLevel::Error,
            ..Default::default()
        };
        app.set_schedule_build_settings(CoreStage::Extract, strict())
            .unwrap();
        app.set_schedule_build_settings(FrameCleanup, strict())
            .unwrap();
        let report = app.inspect_schedule(CoreStage::Extract).unwrap();
        assert!(report.ambiguities.is_empty(), "{report:#?}");
        let report = app.inspect_schedule(FrameCleanup).unwrap();
        assert!(report.ambiguities.is_empty(), "{report:#?}");
        let check_values = |app: &App, resource, component| {
            for &id in &mounted {
                let doc = app.world().non_send::<Ui>().document(id).unwrap();
                for (path, value) in [("resource.score", resource), ("component.score", component)]
                {
                    assert_eq!(
                        doc.data().get(doc.data().find_path(path).unwrap()),
                        Some(&UiValue::I64(value))
                    );
                }
            }
        };
        app.update_with_delta(Duration::ZERO).unwrap();
        check_values(&app, 42, 23);
        app.world_mut().unwrap().resource_mut::<Readout>().score = 17;
        app.world_mut()
            .unwrap()
            .get_mut::<ComponentReadout>(source)
            .unwrap()
            .score = 81;
        app.step_fixed(Duration::from_millis(16)).unwrap();
        check_values(&app, 17, 81);
    }
}

#[derive(Clone, Default)]
struct ManualTransport(Arc<Mutex<Vec<(nara_asset::SegmentGet, nara_asset::SegmentSink)>>>);

impl nara_asset::SegmentTransport for ManualTransport {
    fn get(
        &self,
        request: nara_asset::SegmentGet,
        sink: nara_asset::SegmentSink,
    ) -> Result<Box<dyn Send + Sync>, nara_asset::SegmentError> {
        self.0.lock().unwrap().push((request, sink));
        Ok(Box::new(()))
    }
}

fn update_until(app: &mut App, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "overlay test did not make progress"
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        std::thread::yield_now();
    }
}

#[test]
fn cold_overlay_prefetch_cancels_retries_and_projects_pending_bindings() {
    use nara_asset::{
        AssetAppExt, AssetLoadError, AssetProductRef, AssetServer, NpakEntryKind,
        RuntimeAssetSource, SegmentBudgetConfig, SegmentError, SegmentHttpResponse,
        SegmentedAssetBackend,
        cooked::{
            AssetBuildManifest, AssetSegmentDescriptor, AssetSegmentProduct, NpakCompression,
            NpakInput, SegmentId, encode_npak,
        },
        fret::FretDocumentAsset,
    };

    #[derive(UiBindable, Resource)]
    struct Readout {
        score: i32,
    }

    #[derive(UiBindable, Component)]
    struct ComponentReadout {
        score: i32,
    }

    let boot_id = "ed887534-027e-4735-a0ff-871c4aeefaaf".parse().unwrap();
    let asset_id = "ed887534-027e-4735-a0ff-871c4aeefab0".parse().unwrap();
    let boot_ref = AssetProductRef::primary(boot_id);
    let doc_ref = AssetProductRef::primary(asset_id);
    let bundle = FretDocumentAsset::new(
        include_bytes!("../fixtures/simple.fretb").as_slice().into(),
        Default::default(),
        Default::default(),
        Default::default(),
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    let pack = |reference, kind, bytes| {
        encode_npak(&[NpakInput::for_product(
            reference,
            kind,
            bytes,
            NpakCompression::None,
        )])
        .unwrap()
    };
    let boot = pack(boot_ref, NpakEntryKind::Raw, b"boot");
    let later = pack(doc_ref, NpakEntryKind::FretBundle, &bundle);
    let describe = |bytes: &[u8]| AssetSegmentDescriptor {
        digest: blake3::hash(bytes),
        byte_len: bytes.len() as u64,
        product_count: 1,
        dependencies: Vec::new(),
    };
    let manifest = AssetBuildManifest::new(
        describe(&boot),
        vec![describe(&later)],
        [
            (
                boot_ref,
                AssetSegmentProduct {
                    segment: SegmentId::BOOT,
                    kind: NpakEntryKind::Raw,
                },
            ),
            (
                doc_ref,
                AssetSegmentProduct {
                    segment: SegmentId(1),
                    kind: NpakEntryKind::FretBundle,
                },
            ),
        ]
        .into(),
    )
    .unwrap();
    let transport = ManualTransport::default();
    let backend = SegmentedAssetBackend::new(
        manifest.clone(),
        transport.clone(),
        SegmentBudgetConfig::default(),
    );
    let create_app = |backend: &SegmentedAssetBackend| {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
            .unwrap();
        app.set_asset_source(RuntimeAssetSource::new(backend.clone()))
            .unwrap();
        app
    };
    let mut app = create_app(&backend);

    let overlay = UiOverlay::from_asset(asset_id, "Hud");
    app.bind_world_hud(overlay.id(), "markers").unwrap();
    let world = app.world_mut().unwrap();
    let cancelled = world.spawn(overlay).id();
    let mut views = nara_render_core::ExtractedViews::default();
    views.push(nara_render_core::ExtractedView::from_camera(
        nara_render_core::RenderViewId::try_acquire().unwrap(),
        world.spawn_empty().id(),
        nara_core::RenderLayerMask::DEFAULT,
        nara_render_core::RenderTarget::PrimaryWindow,
        nara_render_core::ViewportRect::new(0, 0, 320, 200).unwrap(),
        nara_render_core::ViewMapping2d::from_orthographic_half_extents(
            nara_core::Mat3::IDENTITY,
            nara_core::Vec2::ONE,
        )
        .unwrap(),
        0,
        None,
    ));
    world.insert_resource(views);
    world.spawn((
        nara_scene::spatial::GlobalTransform::IDENTITY,
        nara_ui::WorldLabel::new("Scout"),
    ));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<nara_ui::ProjectedWorldHud>()
            .items()
            .len(),
        1
    );
    assert!(app.world().non_send::<Ui>().surface_ids().is_empty());
    update_until(&mut app, || transport.0.lock().unwrap().len() == 1);
    assert!(matches!(
        app.world().get::<UiOverlay>(cancelled).unwrap().status(),
        UiOverlayStatus::Pending
    ));
    assert!(app.world().non_send::<Ui>().surface_ids().is_empty());
    let (request, sink) = transport.0.lock().unwrap()[0].clone();
    assert_eq!(request.segment, SegmentId(1));
    app.world_mut().unwrap().despawn(cancelled);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().non_send::<Ui>().surface_ids().len(), 1);
    assert_eq!(
        sink.response(SegmentHttpResponse::Full),
        Err(SegmentError::Cancelled)
    );

    let mut app = create_app(&backend);
    let world = app.world_mut().unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product(doc_ref)
        .unwrap();
    let overlay = UiOverlay::from_document(handle, "Hud");
    let id = overlay.id();
    let overlay_entity = world.spawn(overlay).id();
    let source = world.spawn(ComponentReadout { score: 23 }).id();
    app.insert_resource(Readout { score: 42 })
        .unwrap()
        .bind_ui_resource::<Readout>(id, "resource")
        .unwrap()
        .bind_ui_component::<ComponentReadout>(id, source, "component")
        .unwrap();
    update_until(&mut app, || transport.0.lock().unwrap().len() == 2);
    for _ in 0..3 {
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(app.world().non_send::<Ui>().document(id).is_none());
    }
    transport.0.lock().unwrap()[1]
        .1
        .complete(Err(SegmentError::Transport("temporary failure".into())));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(matches!(
        app.world().get::<UiOverlay>(overlay_entity).unwrap().mount_error(),
        Some(UiOverlayError::Prefetch { reference, source: AssetLoadError::Segment(SegmentError::Transport(message)) })
            if *reference == doc_ref && message == "temporary failure"
    ));
    assert!(
        !app.world()
            .resource::<AssetServer>()
            .leases()
            .is_leased(doc_ref),
        "failed prefetch must release its lease during retry backoff"
    );
    app.update_with_delta(Duration::from_millis(50)).unwrap();
    assert_eq!(transport.0.lock().unwrap().len(), 2);
    app.update_with_delta(Duration::from_millis(50)).unwrap();
    update_until(&mut app, || transport.0.lock().unwrap().len() == 3);
    assert!(
        app.world()
            .resource::<AssetServer>()
            .leases()
            .is_leased(doc_ref),
        "active retry prefetch must re-acquire its product lease"
    );
    let (request, sink) = transport.0.lock().unwrap()[2].clone();
    assert_eq!(request.segment, SegmentId(1));
    sink.response(SegmentHttpResponse::Full).unwrap();
    for chunk in later.chunks(request.max_chunk_bytes) {
        sink.push(chunk).unwrap();
    }
    sink.complete(Ok(()));
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.world().non_send::<Ui>().document(id).is_none() {
        assert!(Instant::now() < deadline, "resident overlay did not mount");
        app.update_with_delta(Duration::ZERO).unwrap();
        std::thread::yield_now();
    }
    assert!(matches!(
        app.world()
            .get::<UiOverlay>(overlay_entity)
            .unwrap()
            .status(),
        UiOverlayStatus::Mounted
    ));
    let assert_values = |app: &App, resource, component| {
        let doc = app.world().non_send::<Ui>().document(id).unwrap();
        for (name, expected) in [("resource.score", resource), ("component.score", component)] {
            let path = doc.data().find_path(name).unwrap();
            assert_eq!(doc.data().get(path), Some(&UiValue::I64(expected)));
        }
    };
    assert_values(&app, 42, 23);
    let world = app.world_mut().unwrap();
    world.resource_mut::<Readout>().score = 17;
    world.get_mut::<ComponentReadout>(source).unwrap().score = 81;
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_values(&app, 17, 81);

    // Terminal prefetch failure must release its lease immediately without retrying.
    let terminal_transport = ManualTransport::default();
    let terminal_backend = SegmentedAssetBackend::new(
        manifest,
        terminal_transport.clone(),
        SegmentBudgetConfig::default(),
    );
    let mut terminal_app = create_app(&terminal_backend);
    let terminal_entity = terminal_app
        .world_mut()
        .unwrap()
        .spawn(UiOverlay::from_asset(asset_id, "Hud"))
        .id();
    update_until(&mut terminal_app, || {
        terminal_transport.0.lock().unwrap().len() == 1
    });
    assert!(
        terminal_app
            .world()
            .resource::<AssetServer>()
            .leases()
            .is_leased(doc_ref)
    );
    let (_, sink) = terminal_transport.0.lock().unwrap()[0].clone();
    sink.complete(Err(SegmentError::Digest));
    terminal_app.update_with_delta(Duration::ZERO).unwrap();
    assert!(matches!(
        terminal_app
            .world()
            .get::<UiOverlay>(terminal_entity)
            .unwrap()
            .mount_error(),
        Some(UiOverlayError::Prefetch {
            reference,
            source: AssetLoadError::Segment(SegmentError::Digest),
        }) if *reference == doc_ref
    ));
    assert!(
        !terminal_app
            .world()
            .resource::<AssetServer>()
            .leases()
            .is_leased(doc_ref),
        "terminal prefetch failure must immediately drop its product lease"
    );
    terminal_app
        .update_with_delta(Duration::from_secs(10))
        .unwrap();
    assert_eq!(terminal_transport.0.lock().unwrap().len(), 1);
}

#[test]
fn unified_mount_checks_both_sides_of_host_contract_and_retires_findings() {
    use nara_ui::{UiBinding, UiBindingDiagnostics, UiBindingIssue, UiDataSource, UiMount};
    #[derive(UiBindable, Resource)]
    struct Model {
        label: String,
        typo: i32,
    }
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    app.insert_resource(Model {
        label: "ready".into(),
        typo: 3,
    })
    .unwrap();
    let doc =
        UiDocument::from_fretb(include_bytes!("../fixtures/control_reload.fretb"), "Hud").unwrap();
    let mount = UiMount::screen(doc)
        .with_layer(7)
        .with_binding(UiBinding::resource::<Model>(""))
        .with_live_preview();
    let id = mount.id();
    assert_eq!(mount.mount(&mut app).unwrap(), id);
    let tick = |app: &mut App| app.update_with_delta(Duration::ZERO).unwrap();
    tick(&mut app);
    let ui = app.world().non_send::<Ui>();
    assert_eq!(ui.overlay_z_order(id), 7);
    {
        let doc = ui.document(id).unwrap();
        let data = doc.data();
        assert_eq!(
            data.get(data.find_path("label").unwrap()).unwrap().as_str(),
            Some("ready")
        );
    }
    let diagnostics = app.world().resource::<UiBindingDiagnostics>();
    let revision = diagnostics.revision;
    for (issue, name) in [
        (UiBindingIssue::MissingAction, "hud.pulse"),
        (UiBindingIssue::MissingState, "rows"),
        (UiBindingIssue::UndeclaredBinding, "typo"),
    ] {
        assert!(
            diagnostics
                .entries
                .iter()
                .any(|d| d.ui == id && d.issue == issue && d.path == name),
            "{:?}",
            diagnostics.entries
        );
    }
    assert_eq!(diagnostics.entries.len(), 3);
    tick(&mut app);
    assert_eq!(
        app.world().resource::<UiBindingDiagnostics>().revision,
        revision
    );
    app.world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .set_data_source(
            id,
            UiDataSource::default()
                .with_action("hud.pulse")
                .with_path("rows"),
        );
    tick(&mut app);
    let diagnostics = app.world().resource::<UiBindingDiagnostics>();
    assert_eq!(diagnostics.revision, revision + 1);
    assert_eq!(diagnostics.entries.len(), 1);
    assert_eq!(diagnostics.entries[0].path, "typo");
    app.world_mut().unwrap().non_send_mut::<Ui>().unmount(id);
    tick(&mut app);
    assert!(
        app.world()
            .resource::<UiBindingDiagnostics>()
            .entries
            .is_empty()
    );
}

#[test]
fn unified_world_component_mount_preflights_all_fields_before_registration() {
    use nara_core::{Mat4, Vec2};
    use nara_ui::{Extent2d, UiBinding, UiMount, UiSurfaceMode};
    #[derive(Component, UiBindable)]
    struct Score {
        score: i32,
    }
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    let entity = app.world_mut().unwrap().spawn(Score { score: 17 }).id();
    let mount = || {
        UiMount::world(
            document(),
            Mat4::IDENTITY,
            Vec2::ONE,
            Extent2d::new(100, 100).unwrap(),
        )
        .with_binding(UiBinding::component::<Score>(entity, "hud"))
    };
    let duplicate = mount().with_binding(UiBinding::component::<Score>(entity, "hud"));
    let failed = duplicate.id();
    assert!(duplicate.mount(&mut app).is_err());
    assert!(app.world().non_send::<Ui>().document(failed).is_none());
    app.bind_ui_component::<Score>(failed, entity, "hud")
        .unwrap();
    let id = mount().mount(&mut app).unwrap();
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let ui = app.world().non_send::<Ui>();
    assert!(matches!(
        ui.surface_mode(id),
        Some(UiSurfaceMode::WorldSpace3d {
            depth_test: true,
            ..
        })
    ));
    let doc = ui.document(id).unwrap();
    let path = doc.data().find_path("hud.score").unwrap();
    assert_eq!(doc.data().get(path), Some(&UiValue::I64(17)));
}

#[derive(Resource, UiBindable)]
struct ProjectedScore {
    score: i32,
}

#[cfg(feature = "world-ui")]
#[test]
fn fixed_step_retires_world_mount_bindings_and_diagnostics() {
    use nara_core::{Mat4, Vec2};
    use nara_ui::{Extent2d, UiBinding, UiBindingDiagnostics, UiMount, WorldUiMount};
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        InputPlugin,
        nara_scene::spatial::SpatialPlugin,
        UiPlugin,
    ))
    .unwrap();
    let size = Extent2d::new(32, 32).unwrap();
    let id = UiMount::world(document(), Mat4::IDENTITY, Vec2::ONE, size)
        .with_binding(UiBinding::resource::<ProjectedScore>("hud"))
        .mount(&mut app)
        .unwrap();
    let entity = app
        .world_mut()
        .unwrap()
        .spawn(WorldUiMount::from_ui_id(id, Vec2::ONE, size))
        .id();
    let step = |app: &mut App| app.step_fixed(Duration::from_millis(16)).unwrap();
    step(&mut app);
    assert_eq!(app.world().non_send::<Ui>().world_ui_id(entity), Some(id));
    assert!(
        !app.world()
            .resource::<UiBindingDiagnostics>()
            .entries
            .is_empty()
    );
    app.world_mut().unwrap().despawn(entity);
    step(&mut app);
    assert!(app.world().non_send::<Ui>().document(id).is_none());
    assert!(
        app.world()
            .resource::<UiBindingDiagnostics>()
            .entries
            .is_empty()
    );
    step(&mut app);
    assert!(
        app.world()
            .resource::<UiBindingDiagnostics>()
            .entries
            .is_empty()
    );
}

#[test]
fn restricted_bundle_contract_honors_host_allowlist() {
    let doc = UiDocument::from_fretb_with_bindings(
        include_bytes!("../fixtures/control_reload.fretb"),
        "Hud",
        nara_ui::FretHostBindings {
            externs: vec!["label".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        doc.host_contract(),
        nara_ui::UiDataSource::default().with_path("label")
    );
}

#[test]
fn resource_removal_and_reinsertion_refresh_projection_state() {
    use nara_ui::{UiBinding, UiBindingDiagnostics, UiBindingIssue, UiMount};
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    app.insert_resource(ProjectedScore { score: 42 }).unwrap();
    let id = UiMount::screen(document())
        .with_binding(UiBinding::resource::<ProjectedScore>("hud"))
        .mount(&mut app)
        .unwrap();
    let check = |app: &mut App, score: Option<i64>| {
        app.update_with_delta(Duration::ZERO).unwrap();
        let diagnostics = app.world().resource::<UiBindingDiagnostics>();
        assert_eq!(
            diagnostics.entries.iter().any(|entry| entry.ui == id
                && entry.path == "hud.score"
                && entry.issue == UiBindingIssue::MissingSource),
            score.is_none()
        );
        let doc = app.world().non_send::<Ui>().document(id).unwrap();
        let value = doc
            .data()
            .get(doc.data().find_path("hud.score").unwrap())
            .unwrap();
        if let Some(score) = score {
            assert_eq!(value, &UiValue::I64(score));
        } else {
            assert!(matches!(value, UiValue::Null | UiValue::I64(0)));
        }
        diagnostics.revision
    };
    let initial = check(&mut app, Some(42));
    app.world_mut().unwrap().remove_resource::<ProjectedScore>();
    assert_eq!(check(&mut app, None), initial + 1);
    assert_eq!(check(&mut app, None), initial + 1);
    app.world_mut()
        .unwrap()
        .insert_resource(ProjectedScore { score: 19 });
    assert_eq!(check(&mut app, Some(19)), initial + 2);
}

#[test]
fn invalid_world_geometry_and_manual_path_conflicts_leave_no_registration() {
    use nara_core::{Mat4, Vec2};
    use nara_ui::{Extent2d, UiBinding, UiDataSource, UiMount};
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    let invalid = [0., -1., f32::NAN].map(|x| {
        UiMount::world(
            document(),
            Mat4::IDENTITY,
            Vec2::new(x, 1.),
            Extent2d::new(2, 2).unwrap(),
        )
    });
    for mount in invalid.into_iter().chain([UiMount::screen(document())
        .with_data_source(UiDataSource::default().with_path("hud.score"))])
    {
        let id = mount.id();
        assert!(matches!(
            mount
                .with_binding(UiBinding::resource::<ProjectedScore>("hud"))
                .mount(&mut app),
            Err(nara_app::PluginError::SetupFailed { .. })
        ));
        assert!(app.world().non_send::<Ui>().document(id).is_none());
        app.bind_ui_resource::<ProjectedScore>(id, "hud").unwrap();
    }
}

#[test]
fn component_missing_source_tracks_availability_and_recovers() {
    use nara_ecs::Disabled;
    use nara_ui::{UiBindingDiagnostics, UiBindingIssue};
    #[derive(UiBindable, Component)]
    struct Score {
        score: i32,
    }
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let id = world.non_send_mut::<Ui>().mount_overlay(document());
    let entity = world.spawn_empty().id();
    app.bind_ui_component::<Score>(id, entity, "hud").unwrap();
    let check = |app: &mut App, missing: bool| {
        app.update_with_delta(Duration::ZERO).unwrap();
        let diagnostics = app.world().resource::<UiBindingDiagnostics>();
        assert_eq!(
            diagnostics.entries.iter().any(|e| e.ui == id
                && e.path == "hud.score"
                && e.issue == UiBindingIssue::MissingSource),
            missing
        );
        diagnostics.revision
    };
    let initial = check(&mut app, true);
    assert_eq!(check(&mut app, true), initial);
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .insert(Score { score: 4 });
    assert!(check(&mut app, false) > initial);
    app.world_mut().unwrap().entity_mut(entity).insert(Disabled);
    check(&mut app, true);
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Disabled>();
    check(&mut app, false);
    app.world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .set_bound_entity(id, None);
    check(&mut app, true);
    app.world_mut()
        .unwrap()
        .non_send_mut::<Ui>()
        .set_bound_entity(id, Some(entity));
    check(&mut app, false);
    app.world_mut().unwrap().despawn(entity);
    check(&mut app, true);
}
