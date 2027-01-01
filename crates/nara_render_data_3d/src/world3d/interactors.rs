use bytemuck::{Pod, Zeroable};
use nara_core::Vec3;
use nara_ecs::{Component, Entity, Resource};
use nara_reflect::{Schema, SchemaValue};
use nara_render_data::RenderLayers;
use nara_scene::{
    WorldOriginOffset3d, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    spatial::{GlobalTransform, Transform},
};
use std::collections::HashMap;

/// Maximum number of interactor rows bound by one shader consumer.
pub const MAX_WORLD_INTERACTORS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub enum InteractorShape3d {
    #[schema(discriminant = 0)]
    Sphere { radius: f32 },
    /// Axis and dimensions are authored in local space.
    #[schema(discriminant = 1)]
    Capsule {
        half_height: f32,
        radius: f32,
        axis: Vec3,
    },
}

#[derive(Clone, Copy, Debug, Component, Schema)]
#[schema(
    id = "nara.WorldInteractor3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
#[require(Transform)]
pub struct WorldInteractor3d {
    pub shape: InteractorShape3d,
    /// Extra influence distance in world units.
    pub radius_falloff: f32,
    pub bend_strength: f32,
    pub wake_strength: f32,
    /// Explicit world-space velocity, in units per virtual second.
    pub velocity_override: Option<Vec3>,
    /// Set on teleport to zero finite-difference velocity. World3d clears this after sampling
    /// an enabled interactor with a finite global transform.
    pub reset_velocity: bool,
    pub enabled: bool,
}

impl Default for WorldInteractor3d {
    fn default() -> Self {
        Self {
            shape: InteractorShape3d::Sphere { radius: 0.5 },
            radius_falloff: 0.5,
            bend_strength: 1.0,
            wake_strength: 1.0,
            velocity_override: None,
            reset_velocity: false,
            enabled: true,
        }
    }
}

/// One 64-byte storage row. A sphere has zero axial half-height.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct GpuWorldInteractor3d {
    pub position_radius: [f32; 4],
    pub axis_half_height: [f32; 4],
    /// XYZ world velocity and W bend strength.
    pub velocity_strength: [f32; 4],
    /// X extra falloff, Y wake strength, ZW reserved.
    pub params: [f32; 4],
}

const _: () = assert!(size_of::<GpuWorldInteractor3d>() == 64);

#[derive(Clone, Default, Resource)]
pub struct WorldInteractorState3d {
    previous: HashMap<Entity, (Vec3, u64)>,
    entities: Vec<Entity>,
    rows: Vec<GpuWorldInteractor3d>,
    generation: u64,
    origin: [f64; 3],
    origin_generation: u64,
    layers: Option<HashMap<Entity, RenderLayers>>,
}

#[cfg(feature = "runtime")]
impl nara_app::FixedResourceCheckpoint for WorldInteractorState3d {
    const KEY: &'static str = "nara.WorldInteractorState3d";
    fn optional() -> bool {
        true
    }
    fn capture(
        &self,
        _: &nara_ecs::World,
    ) -> Result<nara_app::FixedCapturedResource, nara_app::FixedCheckpointError> {
        Ok(crate::capture_resource(self.clone()))
    }
    fn related(&self, _: &nara_ecs::World, entities: &mut Vec<Entity>) {
        entities.extend_from_slice(&self.entities);
    }
    fn encode(&self, _: &nara_ecs::World, out: &mut nara_app::FixedBytes<'_>) {
        out.u64(self.generation);
        out.u64(self.origin_generation);
        for axis in self.origin {
            out.f64(axis);
        }
        out.flag(self.layers.is_some());
        // History and layer maps contain only entities from the current sample.
        let mut samples: Vec<_> = self.samples().collect();
        samples.sort_unstable_by_key(|(entity, _)| out.order(*entity));
        out.len_prefix(samples.len());
        for (entity, row) in samples {
            out.entity(entity);
            out.floats(row.position_radius);
            out.floats(row.axis_half_height);
            out.floats(row.velocity_strength);
            out.floats(row.params);
            out.option(self.previous.get(&entity), |out, (position, generation)| {
                out.floats(position.to_array());
                out.u64(*generation);
            });
            out.option(self.sample_layers(entity, || None), |out, layers| {
                out.u64(layers.bits())
            });
        }
    }
}

impl WorldInteractorState3d {
    /// All active sampled rows. Each render view applies its own GPU budget.
    pub fn rows(&self) -> &[GpuWorldInteractor3d] {
        &self.rows
    }

    /// Returns the rows with their entity identities for deterministic view selection.
    pub fn samples(&self) -> impl ExactSizeIterator<Item = (Entity, GpuWorldInteractor3d)> {
        self.entities.iter().copied().zip(self.rows.iter().copied())
    }

    /// Samples shared interactor data into this state's own velocity history and snapshots.
    pub fn extract<'a>(
        &mut self,
        dt: f32,
        origin: WorldOriginOffset3d,
        interactors: impl Iterator<Item = (Entity, &'a WorldInteractor3d, &'a GlobalTransform)>,
    ) {
        self.layers = None;
        self.sample(
            dt,
            origin,
            interactors.map(|(entity, data, pose)| (entity, data, pose, None)),
        );
    }

    /// Captures each interactor's layer membership together with its transform.
    pub fn extract_layered<'a>(
        &mut self,
        dt: f32,
        origin: WorldOriginOffset3d,
        interactors: impl Iterator<
            Item = (
                Entity,
                &'a WorldInteractor3d,
                &'a GlobalTransform,
                Option<&'a RenderLayers>,
            ),
        >,
    ) {
        self.layers.get_or_insert_default().clear();
        self.sample(dt, origin, interactors);
    }

    /// Resolves a sample's layers. Callers can supply current ECS layers for manual samples.
    pub fn sample_layers(
        &self,
        entity: Entity,
        fallback: impl FnOnce() -> Option<RenderLayers>,
    ) -> Option<RenderLayers> {
        match &self.layers {
            Some(layers) => layers.get(&entity).copied(),
            None => fallback(),
        }
    }

    /// Shifts the current snapshot and the finite-difference baseline into the new origin basis.
    pub fn rebase(&mut self, event: &WorldOriginRebaseEvent, poses: &WorldOriginRebasePoses3d) {
        if self.origin == event.accumulated_offset && self.origin_generation == event.generation {
            return;
        }
        if self.origin_generation.wrapping_add(1) == event.generation {
            for (&entity, row) in self.entities.iter().zip(&mut self.rows) {
                let position = Vec3::from_slice(&row.position_radius);
                row.position_radius[..3].copy_from_slice(
                    &poses
                        .translate_position(entity, position, -event.delta)
                        .to_array(),
                );
            }
            for (&entity, (position, _)) in &mut self.previous {
                *position = poses.translate_position(entity, *position, -event.delta);
            }
        } else {
            self.entities.clear();
            self.rows.clear();
            self.previous.clear();
            if let Some(layers) = &mut self.layers {
                layers.clear();
            }
        }
        self.origin = event.accumulated_offset;
        self.origin_generation = event.generation;
    }

    fn sample<'a>(
        &mut self,
        dt: f32,
        origin: WorldOriginOffset3d,
        interactors: impl Iterator<
            Item = (
                Entity,
                &'a WorldInteractor3d,
                &'a GlobalTransform,
                Option<&'a RenderLayers>,
            ),
        >,
    ) {
        if self.origin != origin.accumulated_offset || self.origin_generation != origin.generation {
            self.previous.clear();
            self.origin = origin.accumulated_offset;
            self.origin_generation = origin.generation;
        }
        self.generation = self.generation.wrapping_add(1);
        self.entities.clear();
        self.rows.clear();
        for (entity, interactor, transform, layers) in interactors {
            let position = transform.translation();
            if !interactor.enabled || !transform.affine().is_finite() {
                continue;
            }
            if let Some((snapshot, &layers)) = self.layers.as_mut().zip(layers) {
                snapshot.insert(entity, layers);
            }
            let previous = self.previous.insert(entity, (position, self.generation));
            let velocity = interactor.velocity_override.unwrap_or_else(|| {
                if interactor.reset_velocity {
                    Vec3::ZERO
                } else {
                    previous
                        .filter(|_| dt > 0.0)
                        .map_or(Vec3::ZERO, |(last, _)| (position - last) / dt)
                }
            });
            self.entities.push(entity);
            self.rows.push(pack(interactor, transform, velocity));
        }
        self.previous
            .retain(|_, (_, generation)| *generation == self.generation);
    }
}

fn pack(
    interactor: &WorldInteractor3d,
    transform: &GlobalTransform,
    velocity: Vec3,
) -> GpuWorldInteractor3d {
    let (radius, segment) = match interactor.shape {
        InteractorShape3d::Sphere { radius } => (radius, Vec3::ZERO),
        InteractorShape3d::Capsule {
            half_height,
            radius,
            axis,
        } => (
            radius,
            transform
                .affine()
                .transform_vector3(axis.normalize_or(Vec3::Y))
                * positive(half_height),
        ),
    };
    let velocity = if velocity.is_finite() {
        velocity
    } else {
        Vec3::ZERO
    };
    GpuWorldInteractor3d {
        position_radius: transform
            .translation()
            .extend(positive(radius * transform.scale().abs().max_element()))
            .to_array(),
        axis_half_height: segment
            .normalize_or(Vec3::Y)
            .extend(positive(segment.length()))
            .to_array(),
        velocity_strength: velocity
            .extend(positive(interactor.bend_strength))
            .to_array(),
        params: [
            positive(interactor.radius_falloff),
            positive(interactor.wake_strength),
            0.0,
            0.0,
        ],
    }
}

use crate::sanitize::nonneg_finite as positive;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::world3d::{VolumetricClouds3d, Water3d};
    use nara_render_data::RenderQualityTier;
    #[cfg(feature = "runtime")]
    #[test]
    fn restored_interactors_replay_the_same_velocity_and_digest() {
        use nara_app::{FixedBytes, FixedResourceCheckpoint, FixedRestorePhase};
        let mut world = nara_ecs::World::new();
        let entity = world.spawn_empty().id();
        let actor = WorldInteractor3d::default();
        let mut state = WorldInteractorState3d::default();
        state.extract(
            1.,
            Default::default(),
            [(entity, &actor, &GlobalTransform::IDENTITY)].into_iter(),
        );
        let saved = state.capture(&world).unwrap();
        let moved = GlobalTransform::from_transform(Transform::from_translation(Vec3::X));
        let step = |state: &mut WorldInteractorState3d| {
            state.extract(
                0.5,
                Default::default(),
                [(entity, &actor, &moved)].into_iter(),
            );
            assert_eq!(state.rows()[0].velocity_strength[0], 2.0);
            let mut bytes = FixedBytes::new(&|_| Some(0));
            state.encode(&nara_ecs::World::new(), &mut bytes);
            bytes.try_finish().unwrap()
        };
        let expected = step(&mut state);
        world.insert_resource(state);
        (saved.restore)(&mut world, FixedRestorePhase::Write).unwrap();
        assert_eq!(
            expected,
            step(&mut world.resource_mut::<WorldInteractorState3d>())
        );
    }

    #[test]
    fn quality_tiers_scale_from_stock_and_custom_baselines_within_bounds() {
        for tier in RenderQualityTier::ALL {
            let water = Water3d::for_quality_tier(tier);
            let clouds = VolumetricClouds3d::for_quality_tier(tier);
            assert_eq!(water, Water3d::default().with_quality_tier(tier));
            assert_eq!(
                clouds,
                VolumetricClouds3d::default().with_quality_tier(tier)
            );
            assert!((8..=64).contains(&clouds.ray_steps));
            assert!((2..=12).contains(&clouds.light_steps));
            assert!((0.25..=1.0).contains(&clouds.resolution_scale));
        }
        let custom_clouds = VolumetricClouds3d::default()
            .with_ray_steps(40)
            .with_quality_tier(RenderQualityTier::Low);
        assert_eq!(custom_clouds.ray_steps, 20);
        let custom_water = Water3d::default()
            .with_subdivisions(64)
            .with_quality_tier(RenderQualityTier::Low);
        assert_eq!(custom_water.subdivisions, 32);
    }

    #[test]
    fn tracks_velocity_and_packs_scaled_capsules_and_spheres() {
        let mut state = WorldInteractorState3d::default();
        let mut world = nara_ecs::World::new();
        let entity = world.spawn_empty().id();
        let mut interactor = WorldInteractor3d::default();
        state.extract(
            1.0,
            Default::default(),
            [(entity, &interactor, &GlobalTransform::IDENTITY)].into_iter(),
        );
        assert_eq!(state.rows()[0].axis_half_height, [0., 1., 0., 0.]);
        interactor.shape = InteractorShape3d::Capsule {
            half_height: 2.0,
            radius: 0.5,
            axis: Vec3::X,
        };
        let transform = GlobalTransform::from_transform(Transform {
            translation: Vec3::X,
            scale: Vec3::splat(2.0),
            ..Default::default()
        });
        state.extract(
            0.5,
            Default::default(),
            [(entity, &interactor, &transform)].into_iter(),
        );
        let row = state.rows()[0];
        assert_eq!(row.position_radius, [1., 0., 0., 1.]);
        assert_eq!(row.axis_half_height, [1., 0., 0., 4.]);
        assert_eq!(row.velocity_strength, [2., 0., 0., 1.]);
        let teleported = GlobalTransform::from_transform(Transform::from_xyz(100.0, 0.0, 0.0));
        interactor.reset_velocity = true;
        state.extract(
            0.5,
            Default::default(),
            [(entity, &interactor, &teleported)].into_iter(),
        );
        assert_eq!(state.rows()[0].velocity_strength, [0., 0., 0., 1.]);
        assert!(interactor.reset_velocity);
        interactor.velocity_override = Some(Vec3::Y);
        state.extract(
            0.5,
            Default::default(),
            [(entity, &interactor, &transform)].into_iter(),
        );
        assert_eq!(state.rows()[0].velocity_strength, [0., 1., 0., 1.]);
    }

    #[cfg(feature = "runtime")]
    #[test]
    fn rebase_uses_per_entity_displacement_and_never_compensates_twice() {
        use nara_app::App;
        use nara_ecs::{ChildOf, Messages};
        use nara_scene::spatial::{FloatingOrigin3d, OriginExempt, SpatialPlugin};

        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        let world = app.world_mut().unwrap();
        world.spawn((FloatingOrigin3d, Transform::from_xyz(8192.0, 0.0, 0.0)));
        let exempt_root = world.spawn(OriginExempt).id();
        let exempt = world
            .spawn((
                ChildOf(exempt_root),
                WorldInteractor3d::default(),
                Transform::from_xyz(3.0, 0.0, 0.0),
            ))
            .id();
        let movable = world
            .spawn((
                WorldInteractor3d::default(),
                Transform::from_xyz(8195.0, 0.0, 0.0),
            ))
            .id();
        world
            .run_system_cached(nara_scene::spatial::propagate_spatial)
            .unwrap();
        let mut state = WorldInteractorState3d::default();
        state.extract(
            1.0,
            Default::default(),
            [exempt, movable].into_iter().map(|entity| {
                (
                    entity,
                    world.get::<WorldInteractor3d>(entity).unwrap(),
                    world.get::<GlobalTransform>(entity).unwrap(),
                )
            }),
        );
        app.update_with_delta(std::time::Duration::ZERO).unwrap();
        let world = app.world();
        let events = world.resource::<Messages<WorldOriginRebaseEvent>>();
        let event = *events.get_cursor().read(events).next().unwrap();
        let poses = world.resource::<WorldOriginRebasePoses3d>();
        state.rebase(&event, poses);
        assert!(state.rows().iter().all(|row| row.position_radius[0] == 3.0));
        state.rebase(&event, poses);
        assert!(state.rows().iter().all(|row| row.position_radius[0] == 3.0));
        state.extract(
            0.5,
            *world.resource::<WorldOriginOffset3d>(),
            [exempt, movable].into_iter().map(|entity| {
                (
                    entity,
                    world.get::<WorldInteractor3d>(entity).unwrap(),
                    world.get::<GlobalTransform>(entity).unwrap(),
                )
            }),
        );
        assert!(
            state
                .rows()
                .iter()
                .all(|row| row.velocity_strength[..3] == [0.0; 3])
        );
        state.rebase(&event, poses);
        assert!(state.rows().iter().all(|row| row.position_radius[0] == 3.0));
    }

    #[test]
    fn retains_all_samples_and_expires_velocity_history() {
        let mut state = WorldInteractorState3d::default();
        let mut world = nara_ecs::World::new();
        let samples: Vec<_> = (0..100)
            .map(|index| {
                (
                    world.spawn_empty().id(),
                    WorldInteractor3d::default(),
                    GlobalTransform::from_transform(Transform::from_xyz(index as f32, 0., 0.)),
                )
            })
            .collect();
        state.extract(
            1.0,
            Default::default(),
            samples
                .iter()
                .map(|(entity, interactor, transform)| (*entity, interactor, transform)),
        );
        assert_eq!(state.rows().len(), samples.len());
        for ((entity, row), (expected, _, transform)) in state.samples().zip(&samples) {
            assert_eq!(entity, *expected);
            assert_eq!(
                Vec3::from_slice(&row.position_radius),
                transform.translation()
            );
        }
        state.extract(1.0, Default::default(), std::iter::empty());
        assert!(state.previous.is_empty() && state.rows().is_empty());
    }
}
