use std::time::Duration;

use nara_asset::AssetPlugin;
use nara_ecs::{Commands, ResMut, Resource, SystemResult};
use nara_input::InputPlugin;
use nara_window::WindowId;

use super::*;
use crate::{UiPlugin, parse_blueprint};

fn document() -> UiDocument {
    UiDocument::new(
        parse_blueprint("@fret(1)\nexport component Hud() { frame }").unwrap(),
        "Hud",
    )
    .unwrap()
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
