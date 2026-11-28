use nara_ecs::World;

use crate::{
    FontFace,
    kernel::{UiCompileError, UiCompiler, UiLimits},
    text::{TextEngine, TextLimits},
    text_input::UiTextEngine,
};

use super::{UiAdapterError, state, state_mut};

/// The primary face followed by explicit fallback faces, in shaping and rasterization order.
#[must_use]
pub fn ui_font_faces(world: &World) -> Option<&[FontFace]> {
    Some(&state(world).ok()?.fonts)
}

/// Replaces the fallback faces without changing the primary face. Surface geometry is
/// recompiled under the new font identities before it can be presented again.
pub fn set_ui_fallback_fonts(
    world: &mut World,
    fallback: Vec<FontFace>,
) -> Result<(), UiAdapterError> {
    let runtime = state(world)?;
    let Some(primary) = runtime.fonts.first() else {
        return Err(UiAdapterError::RuntimeUnavailable);
    };
    let fonts: Vec<_> = std::iter::once(primary.clone()).chain(fallback).collect();
    if fonts == runtime.fonts {
        return Ok(());
    }
    let engine = TextEngine::with_fonts(fonts.clone(), TextLimits::default())
        .map_err(UiCompileError::from)?;
    let compilers = (0..runtime.surfaces.len())
        .map(|_| UiCompiler::with_fonts(fonts.clone(), UiLimits::default()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut runtime = state_mut(world)?;
    runtime.fonts = fonts;
    for (surface, compiler) in runtime.surfaces.values_mut().zip(compilers) {
        surface.compiler = compiler;
        surface.producer = std::sync::Arc::new(());
        surface.candidate = None;
        surface.presented = None;
        surface.interaction.clear_geometry();
    }
    world.insert_resource(UiTextEngine(engine));
    Ok(())
}
