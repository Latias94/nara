use nara_ecs::World;

use crate::{
    FontFace,
    kernel::UiCompileError,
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
    let generation = runtime
        .font_generation
        .checked_add(1)
        .ok_or(UiAdapterError::FontRevisionExhausted)?;
    let engine = TextEngine::with_fonts(fonts.clone(), TextLimits::default())
        .map_err(UiCompileError::from)?;
    let surface_engines = (0..runtime.surfaces.len())
        .map(|_| TextEngine::with_fonts(fonts.clone(), TextLimits::default()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(UiCompileError::from)?;
    let mut runtime = state_mut(world)?;
    runtime.fonts = fonts;
    runtime.font_generation = generation;
    for (surface, text_engine) in runtime.surfaces.values_mut().zip(surface_engines) {
        surface.compiler.replace_text_engine(text_engine);
        surface.slot = surface.slot.with_font_generation(generation);
        surface.candidate = None;
        surface.clear_geometry();
    }
    world.insert_resource(UiTextEngine(engine));
    Ok(())
}
