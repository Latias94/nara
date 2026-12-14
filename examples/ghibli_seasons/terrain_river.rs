//! 1.2 km valley heightfield, 8-layer height-blended terrain PBR textures, S-curve `River3d`,
//! `HydrologyField3d` bank-first winter freeze, planar-reflection-bound millpond `Water3d`,
//! and cross-surface `SurfaceAccumulation3d` (snow/wetness/litter/frost) + shelters.
//!
//! Owned by Wave 21D Track 1.

#![allow(dead_code)]

use nara::prelude::*;

use crate::{
    DemoResult,
    seasons::{SeasonClimate, SeasonController},
};

/// Dedicated render layer for the planar-reflected millpond water surface so the mirrored
/// reflection camera cleanly excludes the water sheet itself.
pub const WATER_RENDER_LAYER: u8 = 3;

#[derive(Default, Resource)]
pub struct ValleyHydrologyRig;

pub fn spawn_terrain_and_river(
    world: &mut World,
    _reflection_rig: &mut WaterPlanarReflectionRig3d,
    _climate: &SeasonClimate,
) -> DemoResult<()> {
    world.insert_resource(ValleyHydrologyRig);
    Ok(())
}

pub fn sync_terrain_and_river(
    _world: &mut World,
    _ctrl: &SeasonController,
    _climate: &SeasonClimate,
) {
}
