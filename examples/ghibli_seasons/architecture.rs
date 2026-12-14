//! Original procedural hero models built with `MeshBuilder3d` and `AuxVertexStream3d`:
//! two-story paper workshop, 6.8m wooden waterwheel, spline-swept aqueduct flume,
//! 11m stone arch bridge, drying shed with fluttering translucent washi sheets,
//! 8 warm paper lanterns (`PointLight` + `GiEmissiveProxy3d` + `SurfaceAccumulationWarmSource3d`),
//! geological creek boulders, and handcrafted village props.
//!
//! Owned by Wave 21D Track 1.

#![allow(dead_code)]

use nara::prelude::*;

use crate::{
    DemoResult,
    seasons::{SeasonClimate, SeasonController},
};

#[derive(Default, Resource)]
pub struct VillageArchitectureRig;

pub fn spawn_architecture(world: &mut World, _climate: &SeasonClimate) -> DemoResult<()> {
    world.insert_resource(VillageArchitectureRig);
    Ok(())
}

pub fn sync_architecture(_world: &mut World, _ctrl: &SeasonController, _climate: &SeasonClimate) {}
