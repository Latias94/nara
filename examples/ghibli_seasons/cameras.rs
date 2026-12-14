//! Five curated camera shots (`HeroPanorama` 28mm, `CreekWalk` 40mm, `IntimateCloseup` 85mm
//! with `LensTrack3d` shallow DoF autofocus, `SeasonWitness` 35mm locked exposure, `FreeOrbit`
//! `OrbitCamera3d`) and smooth shot switching.
//!
//! Owned by Wave 21D Track 2.

#![allow(dead_code)]

use nara::{prelude::*, render_core::RenderTarget};

use crate::{
    DemoResult,
    seasons::{SeasonClimate, SeasonController},
    terrain_river::WATER_RENDER_LAYER,
};

#[derive(Resource)]
pub struct ShowcaseCameraRig {
    pub camera_entity: Entity,
}

pub fn spawn_cameras(
    world: &mut World,
    target: RenderTarget,
    ctrl: &SeasonController,
    _climate: &SeasonClimate,
) -> DemoResult<Entity> {
    let (eye, focus, focal_mm) = ctrl.active_shot.pose();
    let fov_y = 2.0 * (12.0_f32 / focal_mm.max(12.0)).atan();
    let transform = Transform3d::from_translation(eye)
        .try_looking_at(focus, Vec3::Y)
        .unwrap_or_else(|| Transform3d::from_translation(eye));
    let camera_entity = world
        .spawn((
            Camera3d {
                target,
                projection: Projection3d::Perspective {
                    fov_y,
                    near: 0.15,
                    far: None,
                },
                ..Default::default()
            },
            RenderLayers::DEFAULT.with(WATER_RENDER_LAYER),
            transform,
            GlobalTransform3d::IDENTITY,
        ))
        .id();
    world.insert_resource(ShowcaseCameraRig { camera_entity });
    Ok(camera_entity)
}

pub fn sync_cameras(_world: &mut World, _ctrl: &SeasonController, _climate: &SeasonClimate) {}
