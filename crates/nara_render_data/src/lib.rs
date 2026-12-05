//! Headless, GPU- and window-free rendering authoring components and schema registrars.
//!
//! `nara_render_data` sits strictly above `nara_core`, `nara_ecs`, `nara_asset`, `nara_reflect`,
//! and `nara_scene` (one-way `nara_render_data -> nara_scene`) and strictly free of `wgpu`,
//! `winit`, and native audio/input device crates. Both GPU renderers (`nara_render_2d`,
//! `nara_render_3d`, `nara_ui`) and headless tooling (`nara_project`) share exact Rust component
//! identities from this crate.

mod layers;

pub use layers::RenderLayers;
pub use nara_core::RenderLayerMask;

/// Returns built-in render-data component schemas owned by this crate.
///
/// Populated incrementally as built-in 2D/3D/UI render authoring components converge onto
/// direct `#[derive(Schema)]` types in this crate.
pub fn builtin_render_data_schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    use nara_reflect::Schema as _;

    Ok(vec![RenderLayers::type_schema()?])
}

/// Registers the render schemas in the app's installed reflection and scene registries.
#[cfg(feature = "runtime")]
pub fn register_render_data_schemas(
    app: &mut nara_app::App,
) -> Result<(), Box<nara_scene::SceneError>> {
    use nara_reflect::{RegisterSchema as _, Schema as _, component_registry};
    use nara_scene::{RegisterSceneComponent as _, SceneRegistry};

    if app.world().contains_resource::<SceneRegistry>() {
        app.register_scene_component::<RenderLayers>()
            .map_err(Box::new)?;
    } else if let Some(catalog) = component_registry(app.world())
        && !catalog
            .components()
            .iter()
            .any(|schema| schema.id().as_str() == RenderLayers::COMPONENT_ID)
    {
        app.register_schema::<RenderLayers>()
            .map_err(|error| Box::new(nara_scene::SceneError::from(error)))?;
    }
    Ok(())
}
