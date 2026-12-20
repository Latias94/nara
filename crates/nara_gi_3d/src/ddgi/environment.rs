use bytemuck::{Pod, Zeroable};
use nara_core::{Mat3, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    EnvironmentMap, EnvironmentSettings3d, IrradianceProbe3d, Lightmap3d, Lightmap3dSource,
    ProceduralSky, Skybox,
    prelude::{GlobalTransform3d, InheritedVisibility},
};
use nara_render_data::RenderLayers;

use crate::AmbientCubeGrid3d;

// A bounded coverage test for the material pass's static diffuse sources. No SH data
// or lighting energy is copied into the screen pass.
#[derive(Default)]
pub(super) struct Environment {
    boxes: Vec<(Vec3, Mat3, bool)>,
    camera_map: bool,
    baked: bool,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Coverage {
    // Volume count, global environment, low-tier fill, reserved.
    pub(super) info: [f32; 4],
    // Three inverse axes and a raster-relative center per volume.
    volumes: [[[f32; 4]; 4]; 16],
}

fn indoor_fill(ambient: Vec3, static_diffuse: bool) -> f32 {
    if static_diffuse || !ambient.is_finite() {
        return 0.0;
    }
    (0.04 - ambient.max_element()).clamp(0.0, 0.04)
}

impl Environment {
    pub(super) fn capture(world: &World, camera: Entity, layers: RenderLayers) -> Self {
        let ibl_enabled = world
            .get::<EnvironmentSettings3d>(camera)
            .is_none_or(|settings| settings.intensity > 0.0);
        let has_environment = world
            .get::<EnvironmentMap>(camera)
            .is_some_and(|map| map.radiance().is_some() || map.image(world).is_some())
            || world.get::<ProceduralSky>(camera).is_some()
            || world.get::<Skybox>(camera).is_some_and(|sky| {
                sky.procedural.is_some()
                    || sky
                        .image
                        .as_ref()
                        .is_some_and(|image| image.resolve(world).is_some())
            })
            || nara_render_3d::atmospheric_sky_for_view(world, camera).is_some();
        let mut result = Self {
            camera_map: ibl_enabled && has_environment,
            ..Default::default()
        };
        let visible = |entity| {
            world
                .get::<InheritedVisibility>(entity)
                .is_none_or(|v| v.get())
                && layers.intersects(
                    world
                        .get::<RenderLayers>(entity)
                        .copied()
                        .unwrap_or_default(),
                )
        };
        if let Some(mut query) = world.try_query::<(Entity, &Lightmap3d)>() {
            result.baked = query
                .iter(world)
                .any(|(entity, map)| visible(entity) && map.intensity > 0.0);
        }
        if !result.baked
            && let Some(mut query) = world.try_query::<(Entity, &Lightmap3dSource)>()
        {
            result.baked = query.iter(world).any(|(entity, map)| {
                map.atlas.is_some()
                    && map.intensity.is_finite()
                    && map.intensity > 0.0
                    && visible(entity)
                    && world.get::<Lightmap3d>(entity).is_none()
            });
        }
        if let Some(mut query) =
            world.try_query::<(Entity, &GlobalTransform3d, &IrradianceProbe3d)>()
        {
            for (entity, pose, probe) in query.iter(world) {
                if !probe.enabled
                    || !visible(entity)
                    || !probe.intensity.is_finite()
                    || probe.intensity <= 0.0
                    || !probe.half_extents.cmpgt(Vec3::ZERO).all()
                {
                    continue;
                }
                let axes = Mat3::from_mat4(pose.matrix()) * Mat3::from_diagonal(probe.half_extents);
                if axes.determinant() != 0.0 && axes.is_finite() && pose.translation().is_finite() {
                    let inverse = axes.inverse();
                    if inverse.is_finite() {
                        result.boxes.push((pose.translation(), inverse, false));
                    }
                }
            }
        }
        if let Some(mut query) = world.try_query::<(Entity, &AmbientCubeGrid3d)>() {
            for (entity, grid) in query.iter(world) {
                if grid.enabled && visible(entity) && grid.is_valid() {
                    let center = (grid.min + grid.max) * 0.5;
                    let inverse = Mat3::from_diagonal(Vec3::splat(2.) / (grid.max - grid.min));
                    result.boxes.push((center, inverse, true));
                }
            }
        }
        result
    }

    pub(super) fn pack(&self, origin: Vec3, offset: [f64; 3], ambient: Vec3) -> Coverage {
        let mut coverage = Coverage::zeroed();
        let overflow = self.boxes.len() > coverage.volumes.len();
        coverage.info[1] = f32::from(u8::from(self.camera_map));
        // Baked receivers are known only to PBR. Conservatively skip extra fill in
        // baked views and when the compact coverage list cannot represent all probes.
        coverage.info[2] = indoor_fill(ambient, self.camera_map || self.baked || overflow);
        for (&(center, inverse, absolute), slot) in self.boxes.iter().zip(&mut coverage.volumes) {
            let mut relative = center.as_dvec3() - origin.as_dvec3();
            if absolute {
                for axis in 0..3 {
                    relative[axis] -= offset[axis];
                }
            }
            let [x, y, z] = inverse
                .to_cols_array_2d()
                .map(|axis| Vec3::from_array(axis).extend(0.).to_array());
            *slot = [x, y, z, relative.as_vec3().extend(0.).to_array()];
            coverage.info[0] += 1.;
        }
        coverage
    }
}

#[test]
fn low_tier_fills_only_the_missing_ambient_and_never_stacks_on_baked_light() {
    for ambient in [0., 0.01, 0.03, 0.04, 1.] {
        let extra = indoor_fill(Vec3::splat(ambient), false);
        assert!((0.0..=0.04).contains(&extra));
        assert!((ambient + extra - ambient.max(0.04)).abs() < 1e-6);
        assert_eq!(indoor_fill(Vec3::splat(ambient), true), 0.0);
    }
}
