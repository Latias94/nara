//! Lanterns and cloud cover driven by solar elevation.

use super::{
    parts::{matte, part},
    smooth,
};
use nara::prelude::*;
use std::sync::Arc;

const WARM_LIGHT: Color = Color::rgb(1.0, 0.50, 0.19);

#[derive(Component)]
pub(super) struct Lantern {
    unlit: StandardMaterial,
    lit: StandardMaterial,
    power: f32,
    active: bool,
}

#[derive(Clone, Copy)]
pub(super) struct Lamp {
    pub(super) position: Vec3,
    pub(super) size: Vec3,
    pub(super) power: f32,
    pub(super) range: f32,
}

pub(super) fn lantern(world: &mut World, parent: Entity, mesh: &Arc<MeshAsset>, lamp: Lamp) {
    let unlit = matte([0.68, 0.38, 0.11], 0.28);
    let lit = unlit.clone().emissive(Vec3::new(6.2, 2.2, 0.48));
    let core = part(world, parent, mesh, &unlit, lamp.position, lamp.size);
    world.entity_mut(core).insert((
        PointLight {
            color: WARM_LIGHT,
            intensity: 0.0,
            range: lamp.range,
            ..Default::default()
        },
        NotShadowCaster,
        Lantern {
            unlit,
            lit,
            power: lamp.power,
            active: false,
        },
    ));
}

pub(super) fn light_and_weather(
    cycle: Query<&DayNightCycle3d>,
    mut lamps: Query<(&mut PointLight, &mut StandardMaterial, &mut Lantern)>,
    mut clouds: Query<&mut VolumetricClouds3d>,
) {
    let Ok(cycle) = cycle.single() else {
        return;
    };
    let sky = cycle.evaluate();
    let elevation = sky.sun_elevation_rad.to_degrees();
    let daylight = smooth(-9.0, 8.0, elevation);
    let high_sun = smooth(17.0, 40.0, elevation);
    let glow = 1.0 - smooth(-7.5, 23.0, elevation);
    for (mut light, mut material, mut lantern) in &mut lamps {
        let intensity = glow * lantern.power;
        if intensity != light.intensity {
            light.intensity = intensity;
        }
        let active = glow > 0.08;
        if active != lantern.active {
            lantern.active = active;
            *material = if active {
                lantern.lit.clone()
            } else {
                lantern.unlit.clone()
            };
        }
    }

    if let Ok(mut clouds) = clouds.single_mut() {
        let weather = VolumetricClouds3d {
            coverage: 0.20 + daylight * 0.26,
            density: 0.0035 + daylight * (0.0125 - 0.0035 * high_sun),
            ..*clouds
        };
        clouds.set_if_neq(weather);
    }
}
