use std::{collections::HashMap, ops::Deref};

use nara_app::{App, CoreStage, PluginError, VirtualTime};
use nara_core::Vec3;
use nara_ecs::{Entity, IntoScheduleConfigs, IntoSystem, Query, Res, ResMut, Resource, SystemSet};
use nara_render_data::RenderLayers;
use nara_render_data::world3d::WorldInteractorState3d as PackedInteractors;
use nara_scene::{
    WorldOriginOffset3d, WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebaseSet,
    spatial::{GlobalTransform3d, SpatialSet, Transform3d},
};

pub use nara_render_data::world3d::{
    GpuWorldInteractor3d, InteractorShape3d, MAX_WORLD_INTERACTORS, WorldInteractor3d,
};

#[cfg(feature = "render")]
mod view;
#[cfg(feature = "render")]
pub(crate) use view::{InteractorView, interactor_buffer};
#[cfg(feature = "render")]
pub use view::{WorldInteractorSelection, select_layered_interactors, select_view_interactors};

/// World3d's authoritative interactor sampling and velocity reset consumption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct WorldInteractorExtractSet;

/// One CPU sample with its captured render-layer membership.
#[derive(Clone, Copy, Debug)]
pub struct WorldInteractorSample {
    pub entity: Entity,
    pub row: GpuWorldInteractor3d,
    /// Untagged interactors affect every view.
    pub render_layers: Option<RenderLayers>,
}

/// Sampled interactors and the origin basis of their velocity history.
#[derive(Default, Resource)]
pub struct WorldInteractorState3d {
    snapshot: PackedInteractors,
    previous: HashMap<Entity, Vec3>,
    sample_origin: [f64; 3],
    layers: Option<HashMap<Entity, RenderLayers>>,
    staging: Vec<(Entity, WorldInteractor3d, GlobalTransform3d)>,
}

impl Deref for WorldInteractorState3d {
    type Target = PackedInteractors;

    fn deref(&self) -> &Self::Target {
        &self.snapshot
    }
}

impl WorldInteractorState3d {
    /// Samples an independent state. `origin` is the basis of the supplied global transforms.
    /// The caller retains ownership of any velocity reset flags.
    pub fn extract<'a>(
        &mut self,
        dt: f32,
        origin: WorldOriginOffset3d,
        interactors: impl Iterator<Item = (Entity, &'a WorldInteractor3d, &'a GlobalTransform3d)>,
    ) {
        self.layers = None;
        self.sample(
            dt,
            origin,
            interactors.map(|(entity, interactor, pose)| (entity, interactor, pose, None)),
        );
    }

    fn sample<'a>(
        &mut self,
        dt: f32,
        origin: WorldOriginOffset3d,
        interactors: impl Iterator<
            Item = (
                Entity,
                &'a WorldInteractor3d,
                &'a GlobalTransform3d,
                Option<&'a RenderLayers>,
            ),
        >,
    ) {
        self.staging.clear();
        let shift = origin_shift(self.sample_origin, origin.accumulated_offset);
        for (entity, &interactor, &pose, mask) in interactors {
            if !interactor.enabled || !pose.affine().is_finite() {
                continue;
            }
            if let Some((layers, &mask)) = self.layers.as_mut().zip(mask) {
                layers.insert(entity, mask);
            }
            let velocity = interactor.velocity_override.unwrap_or_else(|| {
                if interactor.reset_velocity || dt <= 0.0 {
                    return Vec3::ZERO;
                }
                self.previous.get(&entity).map_or(Vec3::ZERO, |last| {
                    (pose.translation() - shift_position(*last, shift)) / dt
                })
            });
            self.staging.push((
                entity,
                WorldInteractor3d {
                    shape: world_shape(interactor.shape, pose),
                    velocity_override: Some(velocity),
                    ..interactor
                },
                GlobalTransform3d::from_transform(Transform3d::from_translation(
                    pose.translation(),
                )),
            ));
        }
        self.previous.clear();
        self.previous.extend(
            self.staging
                .iter()
                .map(|(entity, _, pose)| (*entity, pose.translation())),
        );
        self.sample_origin = origin.accumulated_offset;
        self.pack_snapshot();
    }

    fn pack_snapshot(&mut self) {
        self.snapshot.extract(
            0.0,
            self.staging
                .iter()
                .map(|(entity, interactor, pose)| (*entity, interactor, pose)),
        );
    }
}

fn origin_shift(from: [f64; 3], to: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|axis| to[axis] - from[axis])
}

fn shift_position(position: Vec3, shift: [f64; 3]) -> Vec3 {
    Vec3::from_array(std::array::from_fn(|axis| {
        (f64::from(position[axis]) - shift[axis]) as f32
    }))
}

fn world_shape(shape: InteractorShape3d, pose: GlobalTransform3d) -> InteractorShape3d {
    // Resolve the sample's shape once, including shear. Its pose now only carries a center,
    // so rebuilding the packed snapshot during an origin shift preserves every other field.
    let scale = pose.scale().abs().max_element();
    match shape {
        InteractorShape3d::Sphere { radius } => InteractorShape3d::Sphere {
            radius: radius * scale,
        },
        InteractorShape3d::Capsule {
            half_height,
            radius,
            axis,
        } => {
            let half_height = if half_height.is_finite() {
                half_height.max(0.0)
            } else {
                0.0
            };
            let segment = pose.affine().transform_vector3(axis.normalize_or(Vec3::Y)) * half_height;
            InteractorShape3d::Capsule {
                half_height: segment.length(),
                radius: radius * scale,
                axis: segment,
            }
        }
    }
}

#[cfg(any(feature = "render", test))]
pub(crate) fn world_interactor_samples(
    world: &nara_ecs::World,
) -> impl Iterator<Item = WorldInteractorSample> + '_ {
    let state = world.get_resource::<WorldInteractorState3d>();
    state
        .into_iter()
        .flat_map(|state| state.samples())
        .map(move |(entity, row)| WorldInteractorSample {
            entity,
            row,
            render_layers: state.and_then(|state| state.layers.as_ref()).map_or_else(
                || world.get::<RenderLayers>(entity).copied(),
                |layers| layers.get(&entity).copied(),
            ),
        })
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<WorldInteractorState3d>()?
        .add_systems(
            WorldOriginRebase,
            rebase_interactors.in_set(WorldOriginRebaseSet),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            // Keep sampling and reset consumption in one scheduled system.
            extract_world_interactors
                .pipe(clear_velocity_resets)
                .in_set(WorldInteractorExtractSet)
                .after(SpatialSet::PostUpdate)
                .after(WorldOriginRebaseSet),
        )?;
    Ok(())
}

/// Samples shared interactor components. Order consumers of the authoritative state after
/// [`WorldInteractorExtractSet`].
pub fn extract_world_interactors(
    time: Res<VirtualTime>,
    origin: Option<Res<WorldOriginOffset3d>>,
    interactors: Query<(
        Entity,
        &WorldInteractor3d,
        &GlobalTransform3d,
        Option<&RenderLayers>,
    )>,
    mut state: ResMut<WorldInteractorState3d>,
) {
    state.layers.get_or_insert_default().clear();
    state.sample(
        time.delta_seconds(),
        origin.as_deref().copied().unwrap_or_default(),
        interactors.iter(),
    );
}

fn rebase_interactors(
    event: Res<WorldOriginRebaseEvent>,
    mut state: ResMut<WorldInteractorState3d>,
) {
    let state = &mut *state;
    let shift = origin_shift(state.sample_origin, event.accumulated_offset);
    for (entity, _, pose) in &mut state.staging {
        let position = shift_position(pose.translation(), shift);
        *pose = GlobalTransform3d::from_transform(Transform3d::from_translation(position));
        state.previous.insert(*entity, position);
    }
    state.sample_origin = event.accumulated_offset;
    state.pack_snapshot();
}

fn clear_velocity_resets(mut interactors: Query<(&mut WorldInteractor3d, &GlobalTransform3d)>) {
    // Clear every sampled candidate, including those culled from the GPU rows.
    for (mut interactor, transform) in &mut interactors {
        if interactor.reset_velocity && interactor.enabled && transform.affine().is_finite() {
            interactor.reset_velocity = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use nara_ecs::{Mut, Schedule, World};

    use super::*;

    #[test]
    fn authoritative_layer_snapshot_follows_the_sampled_state() {
        let mut world = World::new();
        world.init_resource::<VirtualTime>();
        world.init_resource::<WorldInteractorState3d>();
        let original_layers = RenderLayers::layer(2);
        let entity = world
            .spawn((
                WorldInteractor3d::default(),
                GlobalTransform3d::default(),
                original_layers,
            ))
            .id();
        let mut schedule = Schedule::default();
        schedule.add_systems(extract_world_interactors.pipe(clear_velocity_resets));
        schedule.run(&mut world);

        world.entity_mut(entity).remove::<RenderLayers>();
        let original = world_interactor_samples(&world).next().unwrap();
        assert_eq!(original.entity, entity);
        assert_eq!(original.render_layers, Some(original_layers));

        let new_layers = RenderLayers::layer(3);
        world.entity_mut(entity).insert(new_layers);
        world.resource_scope(|world, mut state: Mut<WorldInteractorState3d>| {
            let mut query = world.query::<(Entity, &WorldInteractor3d, &GlobalTransform3d)>();
            state.extract(0.0, WorldOriginOffset3d::default(), query.iter(world));
        });
        let manual = world_interactor_samples(&world).next().unwrap();
        assert_eq!(manual.render_layers, Some(new_layers));

        world.entity_mut(entity).remove::<RenderLayers>();
        schedule.run(&mut world);
        world.entity_mut(entity).insert(new_layers);
        let untagged = world_interactor_samples(&world).next().unwrap();
        assert_eq!(untagged.render_layers, None);

        assert!(world.despawn(entity));
        schedule.run(&mut world);
        assert!(world_interactor_samples(&world).next().is_none());
    }
}
