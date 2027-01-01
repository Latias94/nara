use super::*;
use crate::{HydrologyField3d, River3d, Water3d};
use nara_render_data_3d::{WaterSurfaceEvaluator, freeze_potential};
use nara_scene::WorldWind3d;

// PreparedHydrologyWaterBody3d also captures the simulation timestamp. Cache its
// time-independent evaluator so the swell advances on every presentation.
struct Column {
    water: Water3d,
    placement: Affine3A,
    wind: Option<WorldWind3d>,
    evaluator: WaterSurfaceEvaluator,
}

struct Channel {
    river: River3d,
    freeze: f32,
    field: HydrologyField3d,
}

#[derive(Default)]
pub(super) struct WaterColumns {
    waters: SurfaceExtraction<Water3d>,
    bodies: HashMap<Entity, Column>,
    #[cfg(test)]
    preparations: usize,
    water_query: nara_ecs::CachedQuery<(Entity, &'static Water3d, &'static InheritedVisibility)>,
    river_query: nara_ecs::CachedQuery<(Entity, &'static River3d)>,
    channels: HashMap<Entity, Channel>,
    exclusion_query: nara_ecs::CachedQuery<crate::hydrology::ExclusionQuery<'static>>,
    exclusions: crate::hydrology::Exclusions,
}

impl WaterColumns {
    pub(super) fn has_demand(&mut self, world: &World) -> bool {
        self.water_query.iter(world).any(|(_, water, visible)| {
            visible.get() && water.has_surface() && !water.render_layers.is_empty()
        }) || self.river_query.iter(world).any(|(id, river)| {
            !river.render_layers.is_empty()
                && world.get::<InheritedVisibility>(id).is_none_or(|v| v.get())
        })
    }

    pub(super) fn capture(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        environment: EnvironmentSnapshot3d,
        elapsed: f64,
    ) {
        self.waters.capture(world, frames);
        self.bodies
            .retain(|id, _| world.get::<Water3d>(*id).is_some());
        self.exclusions.capture_all(
            self.exclusion_query.iter(world),
            world.get_resource::<nara_render_data::CameraPresentationPoses>(),
        );
        let frame = environment.current(elapsed);
        let freeze = freeze_potential(frame);
        self.channels
            .retain(|id, _| self.river_query.get(world, *id).is_some());
        // The aggregate field reports only the union of channel layers. Preserve
        // channel identity until visibility, exclusions and bed depth are known.
        for (id, river) in self.river_query.iter(world) {
            if self
                .channels
                .get(&id)
                .is_some_and(|c| c.river == *river && c.freeze == freeze)
            {
                continue;
            }
            let mut field = HydrologyField3d::default();
            field.rebuild([river], [], frame);
            self.channels.insert(
                id,
                Channel {
                    river: river.clone(),
                    freeze,
                    field,
                },
            );
        }
    }

    pub(super) fn submerged(
        &mut self,
        world: &World,
        view: &ExtractedView,
        eye: Vec3,
        visibility: &nara_render_3d::ViewVisibility,
        environment: EnvironmentSnapshot3d,
        elapsed: f64,
    ) -> Option<(Water3d, f32)> {
        if world
            .get::<crate::PlanarReflectionGuard>(view.camera_entity)
            .is_some()
        {
            return None;
        }
        let global = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        let point = crate::gpu::camera_origin(world, view, global).local_to_world_f64(eye);
        let excluded = self.exclusions.active.iter().fold(
            RenderLayers::NONE,
            |layers, (id, volume, inverse, _)| {
                let space = crate::coordinates::WorldCoordResolver::entity(world, *id).origin();
                if volume.contains_world_point(space.world_f64_to_local(point), *inverse) {
                    layers.union(volume.render_layers)
                } else {
                    layers
                }
            },
        );
        let bodies = &mut self.bodies;
        let body = self
            .waters
            .surfaces
            .iter()
            .filter_map(|surface| {
                let water = surface.component;
                if !water.has_surface()
                    || !visibility.sees(surface.entity, water.render_layers)
                    || water.render_layers.intersects(excluded)
                {
                    return None;
                }
                let space = crate::coordinates::WorldCoordResolver::new(
                    global.accumulated_offset,
                    surface.origin_exempt,
                );
                let local = space.origin().world_f64_to_local(point);
                let placement = surface.world_from_local;
                if !water.infinite_ocean {
                    let half = crate::water::displaced_half_extents(surface, environment);
                    let extent = placement.matrix3.abs() * half + Vec3::splat(1e-5);
                    let delta = local - Vec3::from(placement.translation);
                    if delta.x.abs() > extent.x || delta.z.abs() > extent.z || delta.y > extent.y {
                        return None;
                    }
                }
                let (seconds, wind) = water.environment_inputs(environment, elapsed);
                if bodies
                    .get(&surface.entity)
                    .is_none_or(|c| c.water != water || c.placement != placement || c.wind != wind)
                {
                    #[cfg(test)]
                    {
                        self.preparations += 1;
                    }
                    bodies.insert(
                        surface.entity,
                        Column {
                            water,
                            placement,
                            wind,
                            evaluator: water.prepare_surface(placement, wind)?,
                        },
                    );
                }
                let (xz, wave) = bodies[&surface.entity]
                    .evaluator
                    .evaluate(Vec2::new(local.x, local.z), seconds)?;
                if !water.infinite_ocean && xz.abs().cmpgt(water.size * 0.5).any() {
                    return None;
                }
                Some((water, f64::from(wave.height) + space.offset[1]))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1));
        let sample = |field: &HydrologyField3d| {
            let hit = field.sample_river(point)?;
            let depth = hit.surface_y - point[1];
            (depth > 0. && hit.depth > 0. && depth <= f64::from(hit.depth)).then_some(hit.surface_y)
        };
        let channel = if self.channels.is_empty() {
            // A standalone field has no entity ids. Apply the camera mask through
            // the field's own channel filter before it selects the nearest river.
            world.get_resource::<HydrologyField3d>().and_then(|field| {
                if field.river_bounds().is_none() {
                    // Preserve hydrology-only ponds, without resurrecting hidden ECS water.
                    return (excluded.is_empty() && self.water_query.iter(world).next().is_none())
                        .then(|| field.sample(point).map(|hit| hit.surface_y))
                        .flatten();
                }
                let layers = field.river_render_layers();
                let hidden = RenderLayers::from_bits(!visibility.layers().bits()).union(excluded);
                if layers.bits() & !hidden.bits() == 0 {
                    return None;
                }
                if !layers.intersects(hidden) {
                    return sample(field);
                }
                let mut filtered = field.clone();
                let mask = crate::WaterExclusion3d {
                    render_layers: hidden,
                    ..Default::default()
                };
                filtered.set_exclusions(point, [(mask, Affine3A::IDENTITY)]);
                let height = sample(&filtered)?;
                // Never undo a field-owned exclusion when adding view exclusions.
                (!field.is_excluded(point) || sample(field) == Some(height)).then_some(height)
            })
        } else {
            self.channels
                .iter()
                .filter_map(|(&id, channel)| {
                    let layers = channel.river.render_layers;
                    if !visibility.sees(id, layers)
                        || layers.intersects(excluded)
                        || world
                            .get::<InheritedVisibility>(id)
                            .is_some_and(|v| !v.get())
                    {
                        return None;
                    }
                    sample(&channel.field)
                })
                .max_by(f64::total_cmp)
        };
        let (water, height) = body
            .into_iter()
            .chain(channel.map(|height| (crate::WaterPreset3d::MountainRiver.water(), height)))
            .max_by(|a, b| a.1.total_cmp(&b.1))?;
        let depth = (height - point[1]) as f32;
        (depth.is_finite() && depth > 0.).then_some((water, depth))
    }
}

#[test]
fn finite_swell_preparation_is_culled_cached_and_invalidated() {
    use nara_render_core::ViewportRect;
    use nara_render_data::CameraProjection;
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let mut fog = FogExtraction::default();
    let water = Water3d {
        wave_model: nara_render_data_3d::WaterWaveModel::FftSpectrum(Default::default()),
        ..Default::default()
    };
    let id = world
        .spawn((
            water,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();
    assert!(fog.has_demand(&world));
    let frame = |position| {
        crate::gpu::test_frame(
            &world,
            [(
                camera,
                CameraProjection::default()
                    .view_mapping(
                        Mat4::from_translation(position),
                        ViewportRect::new(0, 0, 32, 32).unwrap(),
                    )
                    .unwrap(),
            )],
        )
    };
    for dry in [Vec3::X * 10000., Vec3::Y * 10000.] {
        fog.capture(&world, &[&frame(dry)]);
    }
    assert_eq!(fog.columns.preparations, 0);
    let wet = frame(-Vec3::Y * 2.);
    for _ in 0..3 {
        fog.capture(&world, &[&wet]);
    }
    assert_eq!(fog.columns.preparations, 1);
    world.get_mut::<Water3d>(id).unwrap().wave_speed = 2.;
    fog.capture(&world, &[&wet]);
    assert_eq!(fog.columns.preparations, 2);
    world.despawn(id);
    assert!(!fog.has_demand(&world));
    fog.capture(&world, &[&wet]);
    assert!(fog.columns.bodies.is_empty());
}
