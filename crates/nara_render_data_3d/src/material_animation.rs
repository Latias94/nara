//! 3D material animation registration helpers.

#[cfg(feature = "material-animation")]
use nara_app::{App, PluginError};
#[cfg(feature = "material-animation")]
use nara_render_data::material_animation::{
    MaterialAnimationTarget as Target, MaterialBinding, register_material_animation,
};

/// Registers stock 3D factors independently of the custom shader implementation.
#[cfg(feature = "material-animation")]
pub fn register_standard_material_animation(app: &mut App) -> Result<(), PluginError> {
    register_material_animation(app, "3d.standard", |world, entity, target| {
        let Some(base) = world.get::<crate::StandardMaterial>(entity) else {
            return MaterialBinding::Unhandled;
        };
        if matches!(target, Target::ShaderParameter(_)) {
            return MaterialBinding::Unhandled;
        }
        crate::render_assets3d::material_descriptor(world, &base.0)
            .map_or(MaterialBinding::Waiting, |desc| {
                MaterialBinding::surface(target, desc)
            })
    })
}
