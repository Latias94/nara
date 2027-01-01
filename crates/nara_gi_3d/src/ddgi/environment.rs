use bytemuck::{Pod, Zeroable};
use nara_core::{Mat3, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    EnvironmentMap, EnvironmentSettings3d, IrradianceProbe3d, Lightmap3d, Lightmap3dSource,
    ProceduralSky, Skybox,
    prelude::{GlobalTransform, InheritedVisibility},
};
use nara_render_data::RenderLayers;

use crate::AmbientCubeGrid3d;

// A bounded coverage test for the material pass's static diffuse sources. No SH data
// or lighting energy is copied into the screen pass.
#[derive(Default)]
pub(super) struct Environment {
    boxes: Vec<Volume>,
    camera_map: bool,
    baked: bool,
}

struct Volume {
    entity: Entity,
    center: [f64; 3],
    inverse: Mat3,
    kind: VolumeKind,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum VolumeKind {
    Probe,
    LocalGrid,
    AbsoluteGrid,
}

const CAPACITY: usize = 16;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Coverage {
    // Volume count, global environment, low-tier fill, reserved.
    pub(super) info: [f32; 4],
    // Three inverse axes and a raster-relative center per volume.
    volumes: [[[f32; 4]; 4]; CAPACITY],
}

fn indoor_fill(ambient: Vec3, static_diffuse: bool) -> f32 {
    if static_diffuse || !ambient.is_finite() {
        return 0.0;
    }
    (0.04 - ambient.max_element()).clamp(0.0, 0.04)
}

impl Environment {
    pub(super) fn capture(
        world: &World,
        camera: Entity,
        visibility: &nara_render_data_3d::ViewVisibility,
    ) -> Self {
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
                && visibility.sees(
                    entity,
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
        if let Some(mut query) = world.try_query::<(Entity, &GlobalTransform, &IrradianceProbe3d)>()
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
                if pose.translation().is_finite()
                    && let Some(inverse) = nara_render_3d::ObbInverseAxes::new(axes)
                {
                    result.boxes.push(Volume {
                        entity,
                        center: pose.translation().as_dvec3().to_array(),
                        inverse: inverse.0,
                        kind: VolumeKind::Probe,
                    });
                }
            }
        }
        if let Some(mut query) = world.try_query::<(Entity, &AmbientCubeGrid3d)>() {
            for (entity, grid) in query.iter(world) {
                if grid.enabled && visible(entity) && grid.is_valid() {
                    let center = ((grid.min.as_dvec3() + grid.max.as_dvec3()) * 0.5).to_array();
                    let inv_half_extent = ((grid.max.as_dvec3() - grid.min.as_dvec3()) * 0.5)
                        .recip()
                        .as_vec3();
                    if !inv_half_extent.is_finite() {
                        continue;
                    }
                    let inverse = Mat3::from_diagonal(inv_half_extent);
                    let absolute = !nara_render_3d::is_origin_exempt(world, entity);
                    result.boxes.push(Volume {
                        entity,
                        center,
                        inverse,
                        kind: if absolute {
                            VolumeKind::AbsoluteGrid
                        } else {
                            VolumeKind::LocalGrid
                        },
                    });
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
        // Keep a sorted, fixed-size prefix without allocating in the resolve pass.
        // A single entity may provide both a probe and a grid.
        let mut nearest = [((0_u64, 0_u64, VolumeKind::Probe), 0_usize, [0_f64; 3]); CAPACITY];
        let mut count = 0;
        for (index, volume) in self.boxes.iter().enumerate() {
            let basis = if volume.kind == VolumeKind::AbsoluteGrid {
                offset
            } else {
                [0.; 3]
            };
            let relative: [f64; 3] = std::array::from_fn(|axis| {
                volume.center[axis] - basis[axis] - f64::from(origin[axis])
            });
            if !relative.iter().all(|v| v.is_finite()) {
                continue;
            }
            // Nonnegative squared distances have the same bit and numeric ordering.
            let distance = relative.iter().map(|v| v * v).sum::<f64>();
            let distance_bits = if distance.is_nan() {
                u64::MAX
            } else {
                (distance + 0.0).to_bits()
            };
            let key = (distance_bits, volume.entity.to_bits(), volume.kind);
            let at = nearest[..count].partition_point(|entry| entry.0 < key);
            if at < CAPACITY {
                count = (count + 1).min(CAPACITY);
                nearest.copy_within(at..count - 1, at + 1);
                nearest[at] = (key, index, relative);
            }
        }
        for (&(_, index, relative), slot) in nearest[..count].iter().zip(&mut coverage.volumes) {
            let relative = Vec3::from_array(relative.map(|v| v as f32));
            let [x, y, z] = self.boxes[index]
                .inverse
                .to_cols_array_2d()
                .map(|axis| Vec3::from_array(axis).extend(0.).to_array());
            *slot = [x, y, z, relative.extend(0.).to_array()];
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

#[test]
fn grid_midpoint_is_rebased_before_narrowing_and_honors_camera_exclusions() {
    use nara_render_data_3d::{CameraEntityExclusions3d, ViewVisibility};
    let mut world = World::new();
    let grid = world
        .spawn(AmbientCubeGrid3d {
            min: Vec3::splat(16_777_216.),
            max: Vec3::splat(16_777_218.),
            ..Default::default()
        })
        .id();
    let camera = world.spawn_empty().id();
    let coverage = |world: &World| {
        Environment::capture(
            world,
            camera,
            &ViewVisibility::with_layers(world, camera, RenderLayers::DEFAULT),
        )
        .pack(Vec3::ZERO, [16_777_216.; 3], Vec3::ZERO)
    };
    let packed = coverage(&world);
    assert_eq!(packed.info[0], 1.);
    assert_eq!(packed.volumes[0][3], [1., 1., 1., 0.]);
    world
        .entity_mut(camera)
        .insert(CameraEntityExclusions3d([grid].into()));
    assert_eq!(coverage(&world).info[0], 0.);
}

#[test]
fn exempt_grids_inherit_the_scene_origin_policy() {
    use nara_ecs::bevy_ecs::hierarchy::ChildOf;
    use nara_scene::spatial::OriginExempt;
    let mut world = World::new();
    let camera = world.spawn(OriginExempt).id();
    let parent = world.spawn_empty().id();
    let grid = world
        .spawn((
            ChildOf(parent),
            AmbientCubeGrid3d {
                min: Vec3::ZERO,
                max: Vec3::splat(4.),
                ..Default::default()
            },
        ))
        .id();
    let center = |world: &World| {
        Environment::capture(world, camera, &RenderLayers::DEFAULT.into())
            .pack(Vec3::ONE, [100.; 3], Vec3::ZERO)
            .volumes[0][3]
    };
    assert_eq!(center(&world), [-99., -99., -99., 0.]);
    world.entity_mut(parent).insert(OriginExempt);
    assert_eq!(center(&world), [1., 1., 1., 0.]);
    world.entity_mut(parent).remove::<OriginExempt>();
    world.entity_mut(grid).insert(OriginExempt);
    assert_eq!(center(&world), [1., 1., 1., 0.]);
}

#[test]
fn subnormal_grid_does_not_claim_environment_coverage() {
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    world.spawn(AmbientCubeGrid3d {
        min: Vec3::ZERO,
        max: Vec3::splat(f32::from_bits(1)),
        ..Default::default()
    });
    assert!(
        Environment::capture(&world, camera, &RenderLayers::DEFAULT.into())
            .boxes
            .is_empty()
    );
}

#[test]
fn closest_sixteen_volumes_win_across_rebases_and_archetype_orders() {
    let mut world = World::new();
    let mut environment = Environment::default();
    for distance in (1..=24).rev() {
        let absolute = distance % 2 == 0;
        let x = 5.0 + f64::from(distance) + if absolute { 1000.0 } else { 0.0 };
        environment.boxes.push(Volume {
            entity: world.spawn_empty().id(),
            center: [x, -0., 0.],
            inverse: Mat3::IDENTITY,
            kind: if absolute {
                VolumeKind::AbsoluteGrid
            } else {
                VolumeKind::Probe
            },
        });
    }
    let pack =
        |environment: &Environment| environment.pack(Vec3::X * 5., [1000., 0., 0.], Vec3::ZERO);
    let first = pack(&environment);
    assert_eq!(first.info, [16., 0., 0., 0.]);
    assert_eq!(
        first.volumes.map(|v| v[3][0]),
        std::array::from_fn(|i| (i + 1) as f32)
    );
    environment.boxes.reverse();
    assert_eq!(pack(&environment).volumes, first.volumes);
    // Identical distances at the cutoff must not depend on the iteration order.
    environment.boxes[16].center[0] = 5. - 16.;
    let tied = pack(&environment);
    environment.boxes.reverse();
    assert_eq!(pack(&environment).volumes, tied.volumes);
}
