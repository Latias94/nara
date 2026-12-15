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
    let backend =
        SegmentedAssetBackend::new(manifest, transport.clone(), SegmentBudgetConfig::default());
    let create_app = || {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
            .unwrap();
        app.set_asset_source(RuntimeAssetSource::new(backend.clone()))
            .unwrap();
        app
    };
    let mut app = create_app();

    let overlay = UiOverlay::from_asset(asset_id, "Hud");
    let cancelled = app.world_mut().unwrap().spawn(overlay).id();
    update_until(&mut app, || transport.0.lock().unwrap().len() == 1);
    let (request, sink) = transport.0.lock().unwrap()[0].clone();
    assert_eq!(request.segment, SegmentId(1));
    app.world_mut().unwrap().despawn(cancelled);
    assert_eq!(
        sink.response(SegmentHttpResponse::Full),
        Err(SegmentError::Cancelled)
    );

    let mut app = create_app();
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
    app.update_with_delta(Duration::from_millis(50)).unwrap();
    assert_eq!(transport.0.lock().unwrap().len(), 2);
    app.update_with_delta(Duration::from_millis(50)).unwrap();
    update_until(&mut app, || transport.0.lock().unwrap().len() == 3);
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
}
