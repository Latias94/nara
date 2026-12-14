//! Atmospheric sky, seasonal sun/moon light, `CloudWeatherMap3d`, towering `HeroCloudVolume3d`
//! cumulus, live `CloudIblSummary3d` -> `AtmosphericSky3d.cloud_ibl`, volumetric godrays &
//! 5-ridge watercolor froxel fog, responsive `DdgiVolume3d` + `GiDirtyRegion3d`, SSCS/GTAO/SSIL,
//! TAA, `PainterlySettings3d`, `InkCreaseSettings3d`, AgX HDR, Bloom, and pre-resident
//! 4-season dual-LUT `ColorGradingSettings`.
//!
//! Owned by Wave 21D Track 2.

#![allow(dead_code)]

use nara::prelude::*;

use crate::{
    DemoResult,
    seasons::{SeasonClimate, SeasonController},
};

#[derive(Default, Resource)]
pub struct AtmosphereRig;

pub fn spawn_atmosphere_and_gi(world: &mut World, _climate: &SeasonClimate) -> DemoResult<()> {
    world.insert_resource(AtmosphereRig);
    Ok(())
}

pub fn sync_atmosphere_and_gi(
    _world: &mut World,
    _ctrl: &SeasonController,
    _climate: &SeasonClimate,
) {
}
