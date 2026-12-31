use nara::prelude::{Component, Schema};

#[cfg(any(feature = "desktop", feature = "source", feature = "schema"))]
use nara::prelude::{App, RegisterSceneComponent};

#[derive(Component, Default, Schema)]
#[schema(id = "game.Turntable", version = 1, default, alias = "Turntable")]
pub struct Turntable {
    #[schema(alias = "Radians per second")]
    pub radians_per_second: f32,
}

#[cfg(any(feature = "desktop", feature = "source", feature = "schema"))]
pub fn register_game_components(app: &mut App) -> Result<(), nara::scene::SceneError> {
    app.register_scene_component::<Turntable>()?;
    Ok(())
}

#[cfg(any(feature = "schema", all(feature = "source", any(unix, windows))))]
pub fn game_component_schemas()
-> Result<nara::reflect::ComponentSchemaCatalog, Box<dyn std::error::Error>> {
    use nara::reflect::{ComponentSchemaCatalog, component_registry};
    let mut app = App::new();
    app.add_plugins(nara::MinimalPlugins)?;
    // Cook supplies its own built-ins. Export only components added by the game.
    let builtins = component_registry(app.world())
        .ok_or("component registry unavailable")?
        .clone();
    register_game_components(&mut app)?;
    let registry = component_registry(app.world()).ok_or("component registry unavailable")?;
    Ok(ComponentSchemaCatalog::from_components(
        registry
            .components()
            .iter()
            .filter(|s| builtins.get(s.id().as_str()).is_none())
            .cloned(),
    )?)
}
