use nara_app::{App, CoreStage, PluginError, VirtualTime};
use nara_ecs::{Entity, IntoScheduleConfigs, IntoSystem, Query, Res, ResMut, SystemSet};
use nara_render_data::RenderLayers;
use nara_scene::{
    WorldOriginOffset3d, WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    spatial::{GlobalTransform, OriginRebaseHandlerSet, SpatialConsumerSet},
};

pub use nara_render_data_3d::world3d::{
    GpuWorldInteractor3d, InteractorShape3d, MAX_WORLD_INTERACTORS, WorldInteractor3d,
    WorldInteractorState3d,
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

#[cfg(any(feature = "render", test))]
pub(crate) fn world_interactor_samples(
    world: &nara_ecs::World,
) -> impl Iterator<Item = WorldInteractorSample> + '_ {
    world
        .get_resource::<WorldInteractorState3d>()
        .into_iter()
        .flat_map(move |state| {
            state
                .samples()
                .map(move |(entity, row)| WorldInteractorSample {
                    entity,
                    row,
                    render_layers: state
                        .sample_layers(entity, || world.get::<RenderLayers>(entity).copied()),
                })
        })
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<WorldInteractorState3d>()?
        .add_systems(
            WorldOriginRebase,
            rebase_interactors.in_set(OriginRebaseHandlerSet::World),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            // Keep sampling and reset consumption in one scheduled system.
            extract_world_interactors
                .pipe(clear_velocity_resets)
                .in_set(WorldInteractorExtractSet)
                .in_set(SpatialConsumerSet::UpdateInteractors),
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
        &GlobalTransform,
        Option<&RenderLayers>,
    )>,
    mut state: ResMut<WorldInteractorState3d>,
) {
    state.extract_layered(
        time.delta_seconds(),
        origin.as_deref().copied().unwrap_or_default(),
        interactors.iter(),
    );
}

pub(crate) fn rebase_interactors(
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    mut state: ResMut<WorldInteractorState3d>,
) {
    state.rebase(&event, &poses);
}

fn clear_velocity_resets(mut interactors: Query<(&mut WorldInteractor3d, &GlobalTransform)>) {
    // Clear every sampled candidate, including those culled from the GPU rows.
    for (mut interactor, transform) in &mut interactors {
        if interactor.reset_velocity && interactor.enabled && transform.affine().is_finite() {
            interactor.reset_velocity = false;
        }
    }
}

#[cfg(any(feature = "render", test))]
impl WorldInteractorSample {
    pub(crate) fn eligible(&self, mask: RenderLayers) -> bool {
        self.render_layers
            .is_none_or(|layers| mask.intersects(layers))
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
                GlobalTransform::default(),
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
            let mut query = world.query::<(Entity, &WorldInteractor3d, &GlobalTransform)>();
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
