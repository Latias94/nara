use nara_app::App;
use nara_asset::AssetPlugin;
use nara_ecs::Resource;
use nara_input::InputPlugin;
use nara_ui::{
    Ui, UiDocument, UiOverlay, UiPlugin, UiValue,
    binding::{UiBindable, UiBindingAppExt},
    parse_blueprint,
};
use std::time::Duration;

fn document() -> UiDocument {
    UiDocument::new(
        parse_blueprint("@fret(1)\nexport component Hud() { frame }").unwrap(),
        "Hud",
    )
    .unwrap()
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
