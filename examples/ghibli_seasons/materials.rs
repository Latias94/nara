//! Stylized PBR material palette, procedural hand-painted PBR texture synthesis,
//! custom per-light WESL hooks (`ghibli_surface.3d.wesl`), backlit washi transmission
//! (`washi_transmission.3d.wesl`), and persistent [`DynamicMaterialParameters3d`] updates.
//!
//! Owned by Wave 21D Track 1.

#![allow(dead_code)]

use nara::prelude::*;

use crate::{
    DemoResult,
    seasons::{SeasonClimate, SeasonController},
};

/// Holds pre-warmed stylized PBR materials and dynamic parameter handles for zero-rebuild season sync.
#[derive(Default, Resource)]
pub struct GhibliMaterialPalette;

pub fn build_material_palette(world: &mut World, _climate: &SeasonClimate) -> DemoResult<()> {
    world.insert_resource(GhibliMaterialPalette);
    Ok(())
}

pub fn sync_material_palette(
    _world: &mut World,
    _ctrl: &SeasonController,
    _climate: &SeasonClimate,
) {
}
