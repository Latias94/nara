use nara_ecs::{
    Allow, Changed, DetectChanges, Disabled, Entity, Local, Or, Query, Res, ResMut, Resource,
    World,
    bevy_ecs::{
        entity::EntityHashSet,
        entity_disabling::DefaultQueryFilters,
        lifecycle::{AddEvent, RemoveEvent, RemovedComponents},
        observer::{Observer, On},
    },
};
use nara_scene::{
    EntityIdentity, SceneManager,
    spatial::{ChildOf, GlobalTransform3d, Transform3d},
};

use crate::{BoneSocket, FabrikIk3d, LookAtIk3d, MeshSkin3d, ModelInstance3d, TwoBoneIk3d};

#[derive(Resource, Default)]
pub(super) struct StructureChanged(bool);

pub(super) fn observe(world: &mut World) {
    world.insert_resource(StructureChanged(true));
    let mut components = vec![
        world.register_component::<ChildOf>(),
        world.register_component::<Transform3d>(),
        world.register_component::<GlobalTransform3d>(),
        world.register_component::<BoneSocket>(),
        world.register_component::<LookAtIk3d>(),
        world.register_component::<TwoBoneIk3d>(),
        world.register_component::<FabrikIk3d>(),
        world.register_component::<MeshSkin3d>(),
        world.register_component::<ModelInstance3d>(),
        world.register_component::<EntityIdentity>(),
    ];
    components.extend(
        world
            .get_resource::<DefaultQueryFilters>()
            .into_iter()
            .flat_map(DefaultQueryFilters::disabling_ids),
    );
    components.sort_unstable();
    components.dedup();
    world.spawn(
        Observer::new(|_: On<AddEvent>, mut dirty: ResMut<StructureChanged>| dirty.0 = true)
            .with_components(components.iter().copied()),
    );
    world.spawn(
        Observer::new(|_: On<RemoveEvent>, mut dirty: ResMut<StructureChanged>| dirty.0 = true)
            .with_components(components),
    );
}

type ChangedInputs = (
    Allow<Disabled>,
    Or<(
        Changed<ChildOf>,
        Changed<BoneSocket>,
        Changed<LookAtIk3d>,
        Changed<TwoBoneIk3d>,
        Changed<FabrikIk3d>,
        Changed<MeshSkin3d>,
        Changed<ModelInstance3d>,
        Changed<EntityIdentity>,
    )>,
);

type LocalPoses<'w, 's> =
    Query<'w, 's, (Entity, &'static Transform3d), (Changed<Transform3d>, Allow<Disabled>)>;
type GlobalPoses<'w, 's> = Query<
    'w,
    's,
    (Entity, &'static GlobalTransform3d),
    (Changed<GlobalTransform3d>, Allow<Disabled>),
>;

pub(super) fn changed(
    mut structure: ResMut<StructureChanged>,
    inputs: Query<(), ChangedInputs>,
    manager: Option<Res<SceneManager>>,
    (local, global): (LocalPoses, GlobalPoses),
    (mut removed_local, mut removed_global): (
        RemovedComponents<Transform3d>,
        RemovedComponents<GlobalTransform3d>,
    ),
    mut invalid: Local<(EntityHashSet, EntityHashSet)>,
) -> bool {
    // Joint topology is independent of animation values, except when a pose becomes unusable.
    let (invalid_local, invalid_global) = &mut *invalid;
    let local_changed = validity_changed(
        invalid_local,
        removed_local.read(),
        local.iter().map(|(entity, pose)| {
            (
                entity,
                pose.rotation.is_finite() && pose.affine().is_finite(),
            )
        }),
    );
    let global_changed = validity_changed(
        invalid_global,
        removed_global.read(),
        global
            .iter()
            .map(|(entity, pose)| (entity, pose.affine().is_finite())),
    );
    std::mem::take(&mut structure.0)
        || !inputs.is_empty()
        || manager.is_some_and(|manager| manager.is_changed())
        || local_changed
        || global_changed
}

fn validity_changed(
    invalid: &mut EntityHashSet,
    removed: impl Iterator<Item = Entity>,
    updated: impl Iterator<Item = (Entity, bool)>,
) -> bool {
    for entity in removed {
        invalid.remove(&entity);
    }
    let mut changed = false;
    for (entity, valid) in updated {
        changed |= if valid {
            invalid.remove(&entity)
        } else {
            invalid.insert(entity)
        };
    }
    changed
}
