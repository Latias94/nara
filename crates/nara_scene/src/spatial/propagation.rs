use bevy_ecs::{
    change_detection::{ContiguousRef, DetectChanges, DetectChangesMut, Ref, Tick},
    component::{Component, Mutable},
    entity::{Entity, EntityHashMap, EntityHashSet},
    entity_disabling::Disabled,
    lifecycle::{RemovedComponentReader, RemovedComponents},
    query::{Allow, Has, Or, QueryData, With},
    resource::Resource,
    system::{Local, Query, ResMut, SystemChangeTick, SystemParam},
    world::World,
};

use super::{
    ChildOf, Children, GlobalTransform2d, GlobalTransform3d, InheritedVisibility, Transform2d,
    Transform3d, Visibility,
};

/// Installs the world-owned change cursors for [`propagate_spatial`].
///
/// Register once per world before running propagation. Repeated registration is safe, and
/// the first propagation also initializes spatial entities already in the world.
pub fn register_spatial(world: &mut World) {
    world.init_resource::<DirtySpatial<Transform2d>>();
}

/// System parameter for [`propagate_spatial`].
#[derive(SystemParam)]
pub struct SpatialPropagation<'w, 's> {
    dimension: DimensionPropagation<'w, 's, Transform2d>,
}

/// Installs the world-owned change cursors for [`propagate_spatial_3d`].
pub fn register_spatial_3d(world: &mut World) {
    world.init_resource::<DirtySpatial<Transform3d>>();
}

/// System parameter for [`propagate_spatial_3d`].
#[derive(SystemParam)]
pub struct SpatialPropagation3d<'w, 's> {
    dimension: DimensionPropagation<'w, 's, Transform3d>,
}

trait LocalTransform: Component + Copy + Default {
    type Global: Component<Mutability = Mutable> + Copy + Default + PartialEq;

    fn compose(&self, parent: Self::Global) -> Self::Global;
}

impl LocalTransform for Transform2d {
    type Global = GlobalTransform2d;

    fn compose(&self, parent: GlobalTransform2d) -> GlobalTransform2d {
        GlobalTransform2d(parent.0 * self.affine(), parent.1 + self.z)
    }
}

impl LocalTransform for Transform3d {
    type Global = GlobalTransform3d;

    fn compose(&self, parent: GlobalTransform3d) -> GlobalTransform3d {
        GlobalTransform3d(parent.0 * self.affine())
    }
}

#[derive(SystemParam)]
struct DimensionPropagation<'w, 's, T: LocalTransform> {
    transforms: SpatialEdits<'w, 's, T>,
    visibility: SpatialEdits<'w, 's, Visibility>,
    parents: SpatialEdits<'w, 's, ChildOf>,
    removed_transforms: RemovedComponents<'w, 's, T>,
    removed_visibility: RemovedComponents<'w, 's, Visibility>,
    removed_parents: RemovedComponents<'w, 's, ChildOf>,
    outputs: Query<
        'w,
        's,
        Entity,
        (
            Or<(
                With<<T as LocalTransform>::Global>,
                With<InheritedVisibility>,
            )>,
            Allow<Disabled>,
        ),
    >,
    nodes: Query<'w, 's, SpatialNode<T>, Allow<Disabled>>,
    derived: Query<'w, 's, DerivedSpatial<<T as LocalTransform>::Global>, Allow<Disabled>>,
    dirty: ResMut<'w, DirtySpatial<T>>,
    ticks: SystemChangeTick,
    work: Local<'s, PropagationWork<T>>,
}

/// Updates derived spatial values for changed branches of the native Bevy hierarchy.
///
/// Run after local writes and any deferred hierarchy commands, and before systems that read the
/// resulting globals. Multiple schedules may run this system on the same world. Entities without
/// a local transform or visibility pass through the corresponding parent value. Cyclic branches
/// keep their previous results until their relationships are repaired.
pub fn propagate_spatial(spatial: SpatialPropagation) {
    propagate_dimension(spatial.dimension);
}

/// Updates 3D transforms and visibility for changed branches of the native Bevy hierarchy.
pub fn propagate_spatial_3d(spatial: SpatialPropagation3d) {
    propagate_dimension(spatial.dimension);
}

fn propagate_dimension<T: LocalTransform>(mut spatial: DimensionPropagation<T>) {
    let now = spatial.ticks.this_run();
    let state = &mut *spatial.dirty;
    let dirty = &mut state.entities;
    let missed = queue_removed(
        &spatial.removed_transforms,
        &mut state.removed_transforms,
        dirty,
    ) | queue_removed(
        &spatial.removed_visibility,
        &mut state.removed_visibility,
        dirty,
    ) | queue_removed(&spatial.removed_parents, &mut state.removed_parents, dirty);
    if missed {
        dirty.extend(spatial.outputs.iter());
    }
    let since = state.last_pass.replace(now);
    queue_changed(&spatial.transforms, since, now, dirty);
    queue_changed(&spatial.visibility, since, now, dirty);
    queue_changed(&spatial.parents, since, now, dirty);
    if dirty.is_empty() {
        return;
    }

    spatial.work.find_branches(dirty, &spatial.nodes);
    dirty.clear();

    while let Some((entity, parent)) = spatial.work.branches.pop() {
        let Ok(node) = spatial.nodes.get(entity) else {
            continue;
        };
        let current = parent.with_local(node.transform, node.visibility);
        if let Ok((global, visibility)) = spatial.derived.get_mut(entity) {
            if let Some(mut global) = global {
                global.set_if_neq(current.global);
            }
            if let Some(mut visibility) = visibility {
                visibility.set_if_neq(current.visibility);
            }
        }
        if let Some(children) = node.children {
            spatial
                .work
                .branches
                .extend(children.iter().map(|&child| (child, current)));
        }
    }
}

#[derive(Resource, Default)]
struct DirtySpatial<T: Component> {
    entities: EntityHashSet,
    last_pass: Option<Tick>,
    removed_transforms: RemovedComponentReader<T>,
    removed_visibility: RemovedComponentReader<Visibility>,
    removed_parents: RemovedComponentReader<ChildOf>,
}

#[derive(QueryData)]
struct SpatialNode<T: Component> {
    parent: Option<&'static ChildOf>,
    children: Option<&'static Children>,
    transform: Option<&'static T>,
    visibility: Option<&'static Visibility>,
}

type DerivedSpatial<G> = (
    Option<&'static mut G>,
    Option<&'static mut InheritedVisibility>,
);

type SpatialEdits<'w, 's, T> = Query<'w, 's, (Entity, Ref<'static, T>, Has<Disabled>)>;

fn queue_removed<T: Component>(
    removed: &RemovedComponents<T>,
    reader: &mut RemovedComponentReader<T>,
    dirty: &mut EntityHashSet,
) -> bool {
    if let Some(messages) = removed.messages() {
        let missed = reader.missed_messages(messages) != 0;
        dirty.extend(reader.read(messages).cloned().map(Entity::from));
        missed
    } else {
        false
    }
}

fn queue_changed<T: Component>(
    query: &SpatialEdits<T>,
    since: Option<Tick>,
    now: Tick,
    dirty: &mut EntityHashSet,
) {
    let needs_update = |changed: Tick| since.is_none_or(|since| changed.is_newer_than(since, now));

    if let Ok(tables) = query.contiguous_iter() {
        for (entities, values, _) in tables {
            let (_, ticks) = ContiguousRef::split(values);
            // This system's previous run is no newer than the last pass in this world.
            // A clean table for the query therefore also contains no changes for the shared pass.
            if since.is_some() && ticks.summary_tick_is_changed() == Some(false) {
                continue;
            }
            dirty.extend(
                entities
                    .iter()
                    .zip(ticks.changed())
                    .filter_map(|(&entity, &changed)| needs_update(changed).then_some(entity)),
            );
        }
    } else {
        dirty.extend(
            query.iter().filter_map(|(entity, value, _)| {
                needs_update(value.last_changed()).then_some(entity)
            }),
        );
    }
}

#[derive(Clone, Copy, Default)]
struct SpatialValue<G> {
    global: G,
    visibility: InheritedVisibility,
}

impl<G: Copy> SpatialValue<G> {
    fn with_local<T: LocalTransform<Global = G>>(
        self,
        transform: Option<&T>,
        visibility: Option<&Visibility>,
    ) -> Self {
        let global = transform.map_or(self.global, |local| local.compose(self.global));
        let visibility = match visibility.copied().unwrap_or_default() {
            Visibility::Inherited => self.visibility,
            Visibility::Visible => InheritedVisibility::VISIBLE,
            Visibility::Hidden => InheritedVisibility::HIDDEN,
        };
        Self { global, visibility }
    }
}

#[derive(Clone, Copy)]
enum AncestorState<G> {
    Visiting,
    Clean(SpatialValue<G>),
    Dirty,
    Cyclic,
}

#[derive(Default)]
struct PropagationWork<T: LocalTransform> {
    ancestors: EntityHashMap<AncestorState<T::Global>>,
    path: Vec<(Entity, Option<T>, Option<Visibility>)>,
    branches: Vec<(Entity, SpatialValue<T::Global>)>,
}

impl<T: LocalTransform> PropagationWork<T> {
    fn find_branches(
        &mut self,
        dirty: &EntityHashSet,
        nodes: &Query<SpatialNode<T>, Allow<Disabled>>,
    ) {
        for &entity in dirty {
            let mut cursor = Some(entity);
            let mut state = loop {
                let Some(ancestor) = cursor else {
                    break AncestorState::Clean(SpatialValue::default());
                };
                if let Some(&state) = self.ancestors.get(&ancestor) {
                    break match state {
                        AncestorState::Visiting => AncestorState::Cyclic,
                        state => state,
                    };
                }
                let Ok(node) = nodes.get(ancestor) else {
                    break AncestorState::Clean(SpatialValue::default());
                };
                self.ancestors.insert(ancestor, AncestorState::Visiting);
                self.path
                    .push((ancestor, node.transform.copied(), node.visibility.copied()));
                cursor = node.parent.map(ChildOf::parent);
            };

            for (ancestor, transform, visibility) in self.path.drain(..).rev() {
                if let AncestorState::Clean(parent) = state {
                    state = if dirty.contains(&ancestor) {
                        self.branches.push((ancestor, parent));
                        AncestorState::Dirty
                    } else {
                        AncestorState::Clean(
                            parent.with_local(transform.as_ref(), visibility.as_ref()),
                        )
                    };
                }
                self.ancestors.insert(ancestor, state);
            }
        }
        self.ancestors.clear();
    }
}
