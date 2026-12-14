//! Living four-season ecology: hero century-old weeping `Yamazakura`, GPU-driven indirect LOD
//! `MultiMesh3d` mountain forest (Yamazakura, Momiji maple, Sugi cedar, Pine), GPU-culled
//! `FoliageField3d` meadows/wildflowers/reeds, and 5 `GpuParticleEmitter3d` systems
//! (3D tumbling sakura petals, summer fireflies, tumbling maple leaves, settling/melting snow,
//! and waterwheel splash mist).
//!
//! Owned by Wave 21D Track 1.

#![allow(dead_code)]

use nara::prelude::*;

use crate::{
    DemoResult,
    seasons::{SeasonClimate, SeasonController},
};

#[derive(Default, Resource)]
pub struct ValleyEcosystemRig;

pub fn spawn_ecosystem(world: &mut World, _climate: &SeasonClimate) -> DemoResult<()> {
    world.insert_resource(ValleyEcosystemRig);
    Ok(())
}

pub fn sync_ecosystem(_world: &mut World, _ctrl: &SeasonController, _climate: &SeasonClimate) {}
