#![cfg(all(feature = "scene-3d", feature = "runtime-ui", feature = "scene-cooked"))]

use nara::{prelude::*, reflect::Schema};

#[test]
fn minimal_plugins_registers_world_ui_3d_without_render_3d() {
    let mut app = App::new();
    app.add_plugins(MinimalPlugins).unwrap();
    app.update().unwrap();
    let schema = WorldUi3d::type_schema().unwrap();
    let registry = nara::reflect::component_registry(app.world()).unwrap();
    assert!(
        registry.get(WorldUi3d::COMPONENT_ID).is_some(),
        "MinimalPlugins must register WorldUi3d schema when scene-3d and runtime-ui are enabled"
    );
    let scene_registry = app.world().resource::<SceneRegistry>();
    assert!(
        scene_registry.schema_properties(schema.id()).is_some(),
        "SceneRegistry must register WorldUi3d codec when scene-3d, runtime-ui, and scene-cooked are enabled"
    );
}
