use std::time::Duration;

use nara_asset::AssetPlugin;
use nara_ecs::{Commands, ResMut, Resource, SystemResult};
use nara_input::InputPlugin;
use nara_window::WindowId;

use super::*;
use crate::UiPlugin;

fn document() -> UiDocument {
    UiDocument::from_fretb(include_bytes!("../fixtures/simple.fretb"), "Hud").unwrap()
}

#[derive(Resource, Default)]
struct Mounted(Option<(Entity, UiId)>);

#[test]
fn commands_mount_retarget_hide_replace_and_despawn_an_overlay() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    app.init_resource::<Mounted>()
        .unwrap()
        .add_systems(
            CoreStage::Update,
            |mut commands: Commands, mut mounted: ResMut<Mounted>| -> SystemResult {
                if mounted.0.is_none() {
                    let overlay = UiOverlay::new(document()).with_order(4);
                    let id = overlay.id();
                    mounted.0 = Some((commands.spawn(overlay).id(), id));
                }
                Ok(())
            },
        )
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let (entity, id) = app.world().resource::<Mounted>().0.unwrap();
    let ui = app.world().non_send::<Ui>();
    assert_eq!(
        ui.surface_mode(id),
        Some(UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow
        })
    );
    assert_eq!(ui.overlay_z_order(id), 4);

    let target = RenderTarget::Window(WindowId::new(2));
    let world = app.world_mut().unwrap();
    world.entity_mut(entity).insert(Disabled);
    world.get_mut::<UiOverlay>(entity).unwrap().target = target;
    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    assert_eq!(
        ui.surface_mode(id),
        Some(UiSurfaceMode::ScreenOverlay { target })
    );
    assert!(!ui.surfaces.borrow()[&id].world.visible);
    assert!(ui.document(id).is_some());

    let updated = UiOverlay::new(document());
    let replacement = updated.id();
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .remove::<Disabled>()
        .insert(updated);
    app.step_fixed(Duration::from_millis(16)).unwrap();
    let ui = app.world().non_send::<Ui>();
    assert!(ui.document(id).is_none());
    assert!(ui.document(replacement).is_some());
    app.world_mut().unwrap().despawn(entity);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().non_send::<Ui>().document(replacement).is_none());
}

#[test]
fn cooked_asset_and_reserved_handle_mount_independent_overlays() {
    use std::time::Instant;

    use nara_asset::{
        AssetAppExt, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
        fret::FretDocumentAsset,
        source::{MemoryAssetSource, asset_id_path},
    };

    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    let asset_id = "ed887534-027e-4735-a0ff-871c4aeefaaf".parse().unwrap();
    let reserved_id = "ed887534-027e-4735-a0ff-871c4aeefab0".parse().unwrap();
    let bundle = FretDocumentAsset::new(
        include_bytes!("../fixtures/simple.fretb").as_slice().into(),
        Default::default(),
        Default::default(),
        Default::default(),
    )
    .unwrap();
    let mut source = MemoryAssetSource::new();
    let bytes = bundle.encode_cooked().unwrap();
    source
        .insert(&asset_id_path(asset_id), bytes.clone())
        .unwrap();
    source.insert(&asset_id_path(reserved_id), bytes).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        source,
        [asset_id, reserved_id].map(|id| (id, NpakEntryKind::FretBundle)),
    ))
    .unwrap();

    let world = app.world_mut().unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product(AssetProductRef::primary(reserved_id))
        .unwrap();
    let by_handle = UiOverlay::from_document(handle, "Hud");
    let bad_template = UiOverlay::from_document(handle, "Missing");
    let failed_ui = bad_template.id();
    let by_id = UiOverlay::from_asset(asset_id, "SmallPanelButton").with_order(7);
    let (handle_ui, asset_ui) = (by_handle.id(), by_id.id());
    let entity = world.spawn(by_handle).id();
    let bad_entity = world.spawn(bad_template).id();
    let asset_entity = world.spawn(by_id).id();
    assert!(world.non_send::<Ui>().document(handle_ui).is_none());
    assert!(world.non_send::<Ui>().document(asset_ui).is_none());

    let deadline = Instant::now() + Duration::from_secs(5);
    while [handle_ui, asset_ui]
        .into_iter()
        .any(|id| app.world().non_send::<Ui>().document(id).is_none())
    {
        assert!(
            Instant::now() < deadline,
            "cooked UI documents did not mount"
        );
        app.update_with_delta(Duration::ZERO).unwrap();
        std::thread::yield_now();
    }
    let ui = app.world().non_send::<Ui>();
    assert_ne!(
        ui.document(handle_ui).unwrap().tree().id(),
        ui.document(asset_ui).unwrap().tree().id()
    );
    assert_eq!(ui.overlay_z_order(asset_ui), 7);
    assert!(ui.surfaces.borrow()[&handle_ui].asset.is_some());
    assert!(ui.surfaces.borrow()[&asset_ui].asset.is_some());
    assert!(ui.document(failed_ui).is_none());
    assert!(matches!(
        app.world().get::<UiOverlay>(bad_entity).unwrap().mount_error(),
        Some(UiOverlayError::Mount(UiAssetError::UnknownTemplate(name))) if name == "Missing"
    ));

    ui.surfaces.poison();
    assert!(ui.surface_ids().is_empty());
    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    for (owner, id) in [(entity, handle_ui), (asset_entity, asset_ui)] {
        assert!(matches!(
            app.world().get::<UiOverlay>(owner).unwrap().status(),
            UiOverlayStatus::Mounted
        ));
        assert_eq!(ui.overlay_mounts.get(&owner), Some(&id));
        assert!(ui.surfaces.borrow()[&id].asset.is_some());
    }
    assert_eq!(ui.overlay_z_order(asset_ui), 7);
    app.world_mut().unwrap().despawn(entity);
    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    assert!(ui.document(handle_ui).is_none());
    assert!(ui.document(asset_ui).is_some());
}

#[test]
fn retired_direct_overlay_fails_and_releases_entity_mapping() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    let overlay = UiOverlay::new(document());
    let id = overlay.id();
    let entity = app.world_mut().unwrap().spawn(overlay).id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    assert!(ui.document(id).is_some());
    ui.surfaces.poison();
    app.update_with_delta(Duration::ZERO).unwrap();
    let ui = app.world().non_send::<Ui>();
    assert!(ui.document(id).is_none());
    assert!(!ui.overlay_mounts.contains_key(&entity));
    assert!(matches!(
        app.world().get::<UiOverlay>(entity).unwrap().mount_error(),
        Some(UiOverlayError::DocumentRetired)
    ));
}
