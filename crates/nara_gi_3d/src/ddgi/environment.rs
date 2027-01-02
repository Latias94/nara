use bytemuck::{Pod, Zeroable};
use nara_core::{Mat3, Vec3};
use nara_ecs::{CachedQuery, Entity, EntityRef, World};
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
pub(super) struct ExtractedEnvironment {
    lightmaps: CachedQuery<(EntityRef<'static>, &'static Lightmap3d)>,
    lightmap_sources: CachedQuery<(EntityRef<'static>, &'static Lightmap3dSource)>,
    probes: CachedQuery<(
        EntityRef<'static>,
        &'static GlobalTransform,
        &'static IrradianceProbe3d,
    )>,
    grids: CachedQuery<(EntityRef<'static>, &'static AmbientCubeGrid3d)>,
    baked: Vec<(Entity, RenderLayers)>,
    boxes: Vec<Volume>,
}

struct Volume {
    entity: Entity,
    layers: RenderLayers,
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

pub(super) fn camera_has_environment(world: &World, camera: Entity) -> bool {
    let ibl_enabled = world
        .get::<EnvironmentSettings3d>(camera)
        .is_none_or(|settings| settings.intensity > 0.0);
    if !ibl_enabled {
        return false;
    }
    world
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
        || nara_render_3d::atmospheric_sky_for_view(world, camera).is_some()
}

impl ExtractedEnvironment {
    pub(super) fn capture(&mut self, world: &World, active: bool) {
        self.baked.clear();
        self.boxes.clear();
        if !active {
            return;
        }
        for (entity, map) in self.lightmaps.iter(world) {
            if map.intensity > 0.0 && entity.get::<InheritedVisibility>().is_none_or(|v| v.get()) {
                self.baked.push((
                    entity.id(),
                    entity.get::<RenderLayers>().copied().unwrap_or_default(),
                ));
            }
        }
        for (entity, map) in self.lightmap_sources.iter(world) {
            if map.atlas.is_some()
                && map.intensity.is_finite()
                && map.intensity > 0.0
                && !entity.contains::<Lightmap3d>()
                && entity.get::<InheritedVisibility>().is_none_or(|v| v.get())
            {
                self.baked.push((
                    entity.id(),
                    entity.get::<RenderLayers>().copied().unwrap_or_default(),
                ));
            }
        }
        for (entity, pose, probe) in self.probes.iter(world) {
            if !probe.enabled
                || entity
                    .get::<InheritedVisibility>()
                    .is_some_and(|v| !v.get())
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
                self.boxes.push(Volume {
                    entity: entity.id(),
                    layers: entity.get::<RenderLayers>().copied().unwrap_or_default(),
                    center: pose.translation().as_dvec3().to_array(),
                    inverse: inverse.0,
                    kind: VolumeKind::Probe,
                });
            }
        }
        for (entity, grid) in self.grids.iter(world) {
            if grid.enabled
                && entity.get::<InheritedVisibility>().is_none_or(|v| v.get())
                && grid.is_valid()
            {
                let center = ((grid.min.as_dvec3() + grid.max.as_dvec3()) * 0.5).to_array();
                let inv_half_extent = ((grid.max.as_dvec3() - grid.min.as_dvec3()) * 0.5)
                    .recip()
                    .as_vec3();
                if !inv_half_extent.is_finite() {
                    continue;
                }
                let inverse = Mat3::from_diagonal(inv_half_extent);
                let absolute = !nara_render_3d::is_origin_exempt(world, entity.id());
                self.boxes.push(Volume {
                    entity: entity.id(),
                    layers: entity.get::<RenderLayers>().copied().unwrap_or_default(),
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

    pub(super) fn pack(
        &self,
        camera_map: bool,
        visibility: &nara_render_data_3d::ViewVisibility,
        origin: Vec3,
        offset: [f64; 3],
        ambient: Vec3,
    ) -> Coverage {
        let mut coverage = Coverage::zeroed();
        let baked = self
            .baked
            .iter()
            .any(|&(entity, layers)| visibility.sees(entity, layers));
        coverage.info[1] = f32::from(u8::from(camera_map));
        // Keep a sorted, fixed-size prefix without allocating in the resolve pass.
        // A single entity may provide both a probe and a grid.
        let mut nearest = [((0_u64, 0_u64, VolumeKind::Probe), 0_usize, [0_f64; 3]); CAPACITY];
        let mut count = 0;
        let mut visible_boxes = 0usize;
        for (index, volume) in self.boxes.iter().enumerate() {
            if !visibility.sees(volume.entity, volume.layers) {
                continue;
            }
            visible_boxes += 1;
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
        let overflow = visible_boxes > coverage.volumes.len();
        // Baked receivers are known only to PBR. Conservatively skip extra fill in
        // baked views and when the compact coverage list cannot represent all probes.
        coverage.info[2] = indoor_fill(ambient, camera_map || baked || overflow);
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
    let mut extracted = ExtractedEnvironment::default();
    let mut coverage = |world: &World| {
        extracted.capture(world, true);
        extracted.pack(
            camera_has_environment(world, camera),
            &ViewVisibility::with_layers(world, camera, RenderLayers::DEFAULT),
            Vec3::ZERO,
            [16_777_216.; 3],
            Vec3::ZERO,
        )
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
    let mut extracted = ExtractedEnvironment::default();
    let mut center = |world: &World| {
        extracted.capture(world, true);
        extracted
            .pack(
                camera_has_environment(world, camera),
                &RenderLayers::DEFAULT.into(),
                Vec3::ONE,
                [100.; 3],
                Vec3::ZERO,
            )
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
    world.spawn(AmbientCubeGrid3d {
        min: Vec3::ZERO,
        max: Vec3::splat(f32::from_bits(1)),
        ..Default::default()
    });
    let mut extracted = ExtractedEnvironment::default();
    extracted.capture(&world, true);
    assert!(extracted.boxes.is_empty());
}

#[test]
fn closest_sixteen_volumes_win_across_rebases_and_archetype_orders() {
    let mut world = World::new();
    let mut environment = ExtractedEnvironment::default();
    for distance in (1..=24).rev() {
        let absolute = distance % 2 == 0;
        let x = 5.0 + f64::from(distance) + if absolute { 1000.0 } else { 0.0 };
        environment.boxes.push(Volume {
            entity: world.spawn_empty().id(),
            layers: RenderLayers::DEFAULT,
            center: [x, -0., 0.],
            inverse: Mat3::IDENTITY,
            kind: if absolute {
                VolumeKind::AbsoluteGrid
            } else {
                VolumeKind::Probe
            },
        });
    }
    let visibility = RenderLayers::DEFAULT.into();
    let pack = |environment: &ExtractedEnvironment| {
        environment.pack(
            false,
            &visibility,
            Vec3::X * 5.,
            [1000., 0., 0.],
            Vec3::ZERO,
        )
    };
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

#[test]
fn extracted_environment_filters_layers_and_overflow_per_view_from_one_capture() {
    let mut world = World::new();
    for i in 0..17 {
        world.spawn((
            AmbientCubeGrid3d {
                min: Vec3::new(i as f32 * 4.0, 0.0, 0.0),
                max: Vec3::new(i as f32 * 4.0 + 2.0, 2.0, 2.0),
                ..Default::default()
            },
            RenderLayers::layer(1),
        ));
    }
    world.spawn((
        AmbientCubeGrid3d {
            min: Vec3::ZERO,
            max: Vec3::splat(2.0),
            ..Default::default()
        },
        RenderLayers::DEFAULT,
    ));
    let mut extracted = ExtractedEnvironment::default();
    extracted.capture(&world, true);
    // View on layer 0 sees only 1 volume (no overflow -> low-tier indoor fill active).
    let layer0 = extracted.pack(
        false,
        &RenderLayers::DEFAULT.into(),
        Vec3::ZERO,
        [0.0; 3],
        Vec3::ZERO,
    );
    assert_eq!(layer0.info[0], 1.0);
    assert!(layer0.info[2] > 0.0);
    // View on layer 1 sees 17 volumes (overflow -> low-tier indoor fill suppressed).
    let layer1 = extracted.pack(
        false,
        &RenderLayers::layer(1).into(),
        Vec3::ZERO,
        [0.0; 3],
        Vec3::ZERO,
    );
    assert_eq!(layer1.info[0], 16.0);
    assert_eq!(layer1.info[2], 0.0);
    // Inactive capture clears reusable buffers without panicking.
    extracted.capture(&world, false);
    assert!(extracted.boxes.is_empty());
    assert!(extracted.baked.is_empty());
}
