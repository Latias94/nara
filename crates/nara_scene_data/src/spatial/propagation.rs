use nara_core::Affine3A;
use nara_ecs::{
    Commands, Component, DetectChanges, DetectChangesMut, Entity, Local, On, Or, Query, QueryState,
    Ref, Res, ResMut, Resource, SystemParam, With, Without, World,
    bevy_ecs::{
        change_detection::{ContiguousRef, Tick},
        entity::{EntityHashMap, EntityHashSet},
        lifecycle::{Insert, RemovedComponentReader, RemovedComponents},
        query::{QueryData, QueryFilter},
        system::{SystemAccess, SystemChangeTick, SystemMeta, SystemParamValidationError},
        world::unsafe_world_cell::UnsafeWorldCell,
    },
    query_including_disabled,
};

use super::{
    ChildOf, Children, GlobalRenderOrder2d, GlobalTransform, InheritedVisibility, RenderOrder2d,
    SpatialAffineOverride, Transform, Visibility, render_order::ActiveRenderOrders,
};

/// Installs the shared change cursors. Repeated registration is safe.
pub fn register_spatial(world: &mut World) {
    if !world.contains_resource::<DirtySpatial>() {
        let mut parents = query_including_disabled::<Entity, With<ChildOf>>(world);
        let entities = parents.iter(world).collect();
        world.insert_resource(DirtySpatial {
            entities,
            ..Default::default()
        });
        world.add_observer(
            |inserted: On<Insert<ChildOf>>, mut dirty: ResMut<DirtySpatial>| {
                dirty.entities.insert(inserted.entity);
            },
        );
    }
    if !world.contains_resource::<ActiveRenderOrders>() {
        let mut orders = query_including_disabled::<Entity, With<RenderOrder2d>>(world);
        let count = orders.iter(world).len();
        world.insert_resource(ActiveRenderOrders(count));
    }
}

/// Whether the last publication found a usable parent chain for this live entity.
#[must_use]
pub fn has_valid_spatial_ancestry(world: &World, entity: Entity) -> bool {
    world.get_entity(entity).is_ok()
        && world
            .get_resource::<DirtySpatial>()
            .is_some_and(|state| state.last_pass.is_some() && !state.invalid.contains(&entity))
}

/// Writes the live leaf-to-root path, including transformless relays.
/// Returns false for a missing entity or a hierarchy cycle.
pub fn hierarchy_into(world: &World, entity: Entity, path: &mut Vec<Entity>) -> bool {
    path.clear();
    let parent = |entity| world.get::<ChildOf>(entity).map(ChildOf::parent);
    let mut cursor = Some(entity);
    let mut ahead = cursor;
    while let Some(entity) = cursor {
        if world.get_entity(entity).is_err() {
            return false;
        }
        path.push(entity);
        cursor = parent(entity);
        ahead = ahead.and_then(parent).and_then(parent);
        if cursor.is_some() && cursor == ahead {
            return false;
        }
    }
    true
}

/// The current local affine, including any authoritative attachment input.
#[must_use]
pub fn local_affine(world: &World, entity: Entity) -> Option<Affine3A> {
    let local = world.get::<Transform>(entity)?;
    Some(
        world
            .get::<SpatialAffineOverride>(entity)
            .map_or_else(|| local.affine(), |exact| exact.0.as_affine3a()),
    )
}

/// Reads published painter depth, including inheritance through order-less relays.
#[must_use]
pub fn effective_sub_order_2d(world: &World, entity: Entity) -> f32 {
    if world
        .get_resource::<ActiveRenderOrders>()
        .is_none_or(|count| count.0 == 0)
    {
        return 0.0;
    }
    let parent = |entity| world.get::<ChildOf>(entity).map(ChildOf::parent);
    let mut cursor = Some(entity);
    let mut ahead = cursor;
    while let Some(entity) = cursor {
        if world.get::<RenderOrder2d>(entity).is_some()
            && let Some(order) = world.get::<GlobalRenderOrder2d>(entity)
        {
            return order.sub_order;
        }
        cursor = parent(entity);
        ahead = ahead.and_then(parent).and_then(parent);
        if cursor.is_some() && cursor == ahead {
            break;
        }
    }
    0.0
}

struct SpatialEdits<'w, 's, T: Component> {
    world: UnsafeWorldCell<'w>,
    state: &'s QueryState<(Entity, Ref<'static, T>)>,
    now: Tick,
}

// SAFETY: The read-only query declares all component access. Changing its detection
// cursor does not change the data it can access.
unsafe impl<T: Component> SystemParam for SpatialEdits<'_, '_, T> {
    type State = QueryState<(Entity, Ref<'static, T>)>;
    type Item<'w, 's> = SpatialEdits<'w, 's, T>;

    fn init_state(world: &mut World) -> Self::State {
        query_including_disabled(world)
    }

    fn init_access(
        state: &Self::State,
        meta: &mut SystemMeta,
        access: &mut SystemAccess,
        world: &mut World,
    ) {
        Query::<(Entity, Ref<'static, T>)>::init_access(state, meta, access, world);
    }

    unsafe fn get_param<'w, 's>(
        state: &'s mut Self::State,
        meta: &SystemMeta,
        world: UnsafeWorldCell<'w>,
        tick: Tick,
    ) -> Result<Self::Item<'w, 's>, SystemParamValidationError> {
        // SAFETY: This is the read-only query with the access and world declared above.
        unsafe { Query::<(Entity, Ref<'static, T>)>::get_param(state, meta, world, tick)? };
        Ok(SpatialEdits {
            world,
            state,
            now: tick,
        })
    }
}

impl<T: Component> SpatialEdits<'_, '_, T> {
    fn query(&self, since: Option<Tick>) -> EditQuery<'_, '_, T> {
        // SAFETY: get_param updated this same world's archetypes and registered read access.
        unsafe {
            self.state.query_unchecked_manual_with_ticks(
                self.world,
                since.unwrap_or_default(),
                self.now,
            )
        }
    }
}

struct SpatialQuery<'w, 's, D: QueryData, F: QueryFilter = ()>(Query<'w, 's, D, F>);

// SAFETY: The same QueryState supplies the access declaration and every fetch.
unsafe impl<D: QueryData + 'static, F: QueryFilter + 'static> SystemParam
    for SpatialQuery<'_, '_, D, F>
{
    type State = QueryState<D, F>;
    type Item<'w, 's> = SpatialQuery<'w, 's, D, F>;

    fn init_state(world: &mut World) -> Self::State {
        query_including_disabled(world)
    }

    fn init_access(
        state: &Self::State,
        meta: &mut SystemMeta,
        access: &mut SystemAccess,
        world: &mut World,
    ) {
        Query::<D, F>::init_access(state, meta, access, world);
    }

    unsafe fn get_param<'w, 's>(
        state: &'s mut Self::State,
        meta: &SystemMeta,
        world: UnsafeWorldCell<'w>,
        tick: Tick,
    ) -> Result<Self::Item<'w, 's>, SystemParamValidationError> {
        // SAFETY: The caller supplies the world and access registered by Query.
        unsafe { Query::<D, F>::get_param(state, meta, world, tick) }.map(SpatialQuery)
    }
}

/// Queries and change cursors used by the unified propagation pass.
#[derive(SystemParam)]
pub struct SpatialPropagation<'w, 's> {
    transforms: SpatialEdits<'w, 's, Transform>,
    overrides: SpatialEdits<'w, 's, SpatialAffineOverride>,
    visibility: SpatialEdits<'w, 's, Visibility>,
    orders: SpatialEdits<'w, 's, RenderOrder2d>,
    active_orders: Res<'w, ActiveRenderOrders>,
    orphans: SpatialQuery<'w, 's, Entity, (With<GlobalRenderOrder2d>, Without<RenderOrder2d>)>,
    removed_transforms: RemovedComponents<'w, 's, Transform>,
    removed_overrides: RemovedComponents<'w, 's, SpatialAffineOverride>,
    removed_visibility: RemovedComponents<'w, 's, Visibility>,
    removed_parents: RemovedComponents<'w, 's, ChildOf>,
    removed_orders: RemovedComponents<'w, 's, RenderOrder2d>,
    outputs: SpatialOutputs<'w, 's>,
    nodes: SpatialQuery<'w, 's, SpatialNode>,
    derived: SpatialQuery<'w, 's, DerivedSpatial>,
    dirty: ResMut<'w, DirtySpatial>,
    ticks: SystemChangeTick,
    work: Local<'s, PropagationWork>,
    commands: Commands<'w, 's>,
}

/// Publishes changed spatial branches. Relays inherit spatial values and cyclic branches keep
/// their previous results until their relationships are repaired.
pub fn propagate_spatial(mut spatial: SpatialPropagation) {
    let now = spatial.ticks.this_run();
    let state = &mut *spatial.dirty;
    let dirty = &mut state.entities;
    let active_orders = spatial.active_orders.0 != 0;
    let removed_orders = spatial.removed_orders.messages().is_some_and(|messages| {
        if active_orders {
            queue_removed(&spatial.removed_orders, &mut state.removed_orders, dirty)
        } else {
            state.removed_orders.clear(messages);
            false
        }
    });
    let missed = queue_removed(
        &spatial.removed_transforms,
        &mut state.removed_transforms,
        dirty,
    ) | queue_removed(
        &spatial.removed_overrides,
        &mut state.removed_overrides,
        dirty,
    ) | removed_orders
        | queue_removed(
            &spatial.removed_visibility,
            &mut state.removed_visibility,
            dirty,
        )
        | queue_removed(&spatial.removed_parents, &mut state.removed_parents, dirty);
    if missed {
        state.invalid.clear();
        dirty.extend(spatial.outputs.0.iter());
    }
    let since = state.last_pass.replace(now);
    let scanned = queue_changed(&spatial.transforms.query(since), since, now, dirty);
    #[cfg(test)]
    {
        state.transform_rows_scanned = scanned;
    }
    let _ = scanned;
    queue_changed(&spatial.overrides.query(since), since, now, dirty);
    queue_changed(&spatial.visibility.query(since), since, now, dirty);
    let orders = active_orders.then(|| spatial.orders.query(since));
    if let Some(orders) = orders.as_ref() {
        queue_changed(orders, since, now, dirty);
    }
    if !dirty.is_empty() {
        spatial
            .work
            .find_branches(dirty, &spatial.nodes.0, orders.as_ref());
        dirty.clear();
    }
    for entity in &spatial.orphans.0 {
        remove_orphan(&mut spatial.commands, entity);
    }
    apply_branches(spatial, false);
}

/// Publishes these subtrees without consuming any pending changes from the shared cursor.
pub fn propagate_dirty_entities(
    world: &mut World,
    roots: &[Entity],
) -> Result<(), nara_ecs::error::BevyError> {
    if !roots.is_empty() {
        register_spatial(world);
        world.run_system_cached_with(explicit_branches, roots)?;
    }
    Ok(())
}

fn explicit_branches(
    roots: nara_ecs::bevy_ecs::system::InRef<[Entity]>,
    mut spatial: SpatialPropagation,
    mut dirty: Local<EntityHashSet>,
) {
    // Keep this set separate from the normal pass, which may have held every entity at startup.
    dirty.extend(roots.0.iter().copied());
    let orders = (spatial.active_orders.0 != 0).then(|| spatial.orders.query(None));
    spatial
        .work
        .find_branches(&dirty, &spatial.nodes.0, orders.as_ref());
    dirty.clear();
    apply_branches(spatial, true);
}

fn remove_orphan(commands: &mut Commands, entity: Entity) {
    commands.queue(move |world: &mut World| {
        if let Ok(mut entity) = world.get_entity_mut(entity)
            && !entity.contains::<RenderOrder2d>()
        {
            entity.remove::<GlobalRenderOrder2d>();
        }
    });
}

fn apply_branches(mut spatial: SpatialPropagation, explicit: bool) {
    let orders = (spatial.active_orders.0 != 0).then(|| spatial.orders.query(None));
    let orders = orders.as_ref();
    let state = &mut *spatial.dirty;
    #[cfg(test)]
    {
        state.branches_visited = 0;
    }
    let mut invalid_visited = EntityHashSet::default();
    while let Some(entity) = spatial.work.invalid.pop() {
        if let Ok((_, children, ..)) = spatial.nodes.0.get(entity) {
            if explicit && spatial.orphans.0.contains(entity) {
                remove_orphan(&mut spatial.commands, entity);
            }
            let first = state.invalid.insert(entity);
            if (if explicit {
                invalid_visited.insert(entity)
            } else {
                first
            }) && let Some(children) = children
            {
                spatial.work.invalid.extend(children.iter().copied());
            }
        } else {
            state.invalid.remove(&entity);
        }
    }
    while let Some((entity, parent)) = spatial.work.branches.pop() {
        #[cfg(test)]
        {
            state.branches_visited += 1;
        }
        state.invalid.remove(&entity);
        let Ok((_, children, transform, exact, visibility)) = spatial.nodes.0.get(entity) else {
            continue;
        };
        let order = orders.and_then(|query| read_order(query, entity));
        if explicit && order.is_none() && spatial.orphans.0.contains(entity) {
            remove_orphan(&mut spatial.commands, entity);
        }
        let current = parent.with_local(transform, exact, visibility, order);
        if let Ok((global, visibility, global_order)) = spatial.derived.0.get_mut(entity) {
            if let Some(mut global) = global {
                global.set_if_neq(current.global);
            }
            if let Some(mut visibility) = visibility {
                visibility.set_if_neq(current.visibility);
            }
            if let (Some(mut global), Some(local)) = (global_order, order) {
                global.set_if_neq(GlobalRenderOrder2d {
                    layer: local.layer,
                    sub_order: current.sub_order,
                    y_sort_offset: local.y_sort_offset,
                    sort_group: local.sort_group,
                });
            }
        }
        if let Some(children) = children {
            spatial
                .work
                .branches
                .extend(children.iter().map(|&child| (child, current)));
        }
    }
}

#[derive(Resource, Default)]
struct DirtySpatial {
    entities: EntityHashSet,
    invalid: EntityHashSet,
    last_pass: Option<Tick>,
    removed_transforms: RemovedComponentReader<Transform>,
    removed_overrides: RemovedComponentReader<SpatialAffineOverride>,
    removed_orders: RemovedComponentReader<RenderOrder2d>,
    removed_visibility: RemovedComponentReader<Visibility>,
    removed_parents: RemovedComponentReader<ChildOf>,
    #[cfg(test)]
    transform_rows_scanned: usize,
    #[cfg(test)]
    branches_visited: usize,
}

type SpatialNode = (
    Option<&'static ChildOf>,
    Option<&'static Children>,
    Option<&'static Transform>,
    Option<&'static SpatialAffineOverride>,
    Option<&'static Visibility>,
);

type DerivedSpatial = (
    Option<&'static mut GlobalTransform>,
    Option<&'static mut InheritedVisibility>,
    Option<&'static mut GlobalRenderOrder2d>,
);

type SpatialOutputs<'w, 's> = SpatialQuery<
    'w,
    's,
    Entity,
    Or<(
        With<GlobalTransform>,
        With<InheritedVisibility>,
        With<GlobalRenderOrder2d>,
    )>,
>;
type EditQuery<'w, 's, T> = Query<'w, 's, (Entity, Ref<'static, T>)>;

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
    query: &EditQuery<T>,
    since: Option<Tick>,
    now: Tick,
    dirty: &mut EntityHashSet,
) -> usize {
    let mut scanned = 0;
    let needs_update = |changed: Tick| since.is_none_or(|since| changed.is_newer_than(since, now));

    if let Ok(tables) = query.contiguous_iter() {
        for (entities, values) in tables {
            let (_, ticks) = ContiguousRef::split(values);
            if since.is_some() && ticks.summary_tick_is_changed() == Some(false) {
                continue;
            }
            scanned += entities.len();
            dirty.extend(
                entities
                    .iter()
                    .zip(ticks.changed())
                    .filter_map(|(&entity, &changed)| needs_update(changed).then_some(entity)),
            );
        }
    } else {
        for (entity, value) in query.iter() {
            scanned += 1;
            if needs_update(value.last_changed()) {
                dirty.insert(entity);
            }
        }
    }
    scanned
}

fn read_order(query: &EditQuery<RenderOrder2d>, entity: Entity) -> Option<RenderOrder2d> {
    query.get(entity).ok().map(|(_, order)| *order)
}

#[derive(Clone, Copy, Default)]
struct SpatialValue {
    global: GlobalTransform,
    visibility: InheritedVisibility,
    sub_order: f32,
}

impl SpatialValue {
    fn with_local(
        self,
        transform: Option<&Transform>,
        exact: Option<&SpatialAffineOverride>,
        visibility: Option<&Visibility>,
        order: Option<RenderOrder2d>,
    ) -> Self {
        let global = transform.map_or(self.global, |local| {
            GlobalTransform(exact.map_or_else(
                || self.global.0 * local.affine(),
                |exact| (self.global.0.as_daffine3() * exact.0).as_affine3a(),
            ))
        });
        let visibility = match visibility.copied().unwrap_or_default() {
            Visibility::Inherited => self.visibility,
            Visibility::Visible => InheritedVisibility::VISIBLE,
            Visibility::Hidden => InheritedVisibility::HIDDEN,
        };
        let sub_order = order.map_or(self.sub_order, |local| self.sub_order + local.sub_order);
        Self {
            global,
            visibility,
            sub_order,
        }
    }
}

#[derive(Clone, Copy)]
enum AncestorState {
    Visiting,
    Clean(SpatialValue),
    Dirty,
    Cyclic,
}

type AncestorLocal = (
    Entity,
    Option<Transform>,
    Option<SpatialAffineOverride>,
    Option<Visibility>,
);

#[derive(Default)]
struct PropagationWork {
    ancestors: EntityHashMap<AncestorState>,
    path: Vec<AncestorLocal>,
    branches: Vec<(Entity, SpatialValue)>,
    invalid: Vec<Entity>,
}

impl PropagationWork {
    fn find_branches(
        &mut self,
        dirty: &EntityHashSet,
        nodes: &Query<SpatialNode>,
        orders: Option<&EditQuery<RenderOrder2d>>,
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
                let Ok((parent, _, transform, exact, visibility)) = nodes.get(ancestor) else {
                    self.invalid.push(ancestor);
                    break AncestorState::Clean(SpatialValue::default());
                };
                self.ancestors.insert(ancestor, AncestorState::Visiting);
                self.path.push((
                    ancestor,
                    transform.copied(),
                    exact.copied(),
                    visibility.copied(),
                ));
                cursor = parent.map(ChildOf::parent);
            };
            for (ancestor, transform, exact, visibility) in self.path.drain(..).rev() {
                if let AncestorState::Clean(parent) = state {
                    state = if dirty.contains(&ancestor) {
                        self.branches.push((ancestor, parent));
                        AncestorState::Dirty
                    } else {
                        let order = orders.and_then(|query| read_order(query, ancestor));
                        AncestorState::Clean(parent.with_local(
                            transform.as_ref(),
                            exact.as_ref(),
                            visibility.as_ref(),
                            order,
                        ))
                    };
                }
                self.ancestors.insert(ancestor, state);
            }
            if matches!(state, AncestorState::Cyclic) {
                self.invalid.push(entity);
            }
        }
        self.ancestors.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Vec3;

    #[test]
    fn explicit_publication_cleans_only_orphans_in_requested_branches() {
        let mut world = World::new();
        register_spatial(&mut world);
        let parent = world.spawn_empty().id();
        let inside = world
            .spawn((ChildOf(parent), RenderOrder2d::default()))
            .id();
        let outside = world.spawn(RenderOrder2d::default()).id();
        world.run_system_cached(propagate_spatial).unwrap();
        for entity in [inside, outside] {
            world.entity_mut(entity).remove::<RenderOrder2d>();
        }
        propagate_dirty_entities(&mut world, &[parent]).unwrap();
        assert!(world.get::<GlobalRenderOrder2d>(inside).is_none());
        assert!(world.get::<GlobalRenderOrder2d>(outside).is_some());
        world.run_system_cached(propagate_spatial).unwrap();
        assert!(world.get::<GlobalRenderOrder2d>(outside).is_none());
    }

    #[test]
    fn removing_final_order_skips_its_branch_and_cleans_the_orphan() {
        let mut world = World::new();
        let root = world
            .spawn(RenderOrder2d {
                sub_order: 10.0,
                ..Default::default()
            })
            .id();
        let mut leaf = root;
        for _ in 0..64 {
            leaf = world.spawn(ChildOf(leaf)).id();
        }
        register_spatial(&mut world);
        world.run_system_cached(propagate_spatial).unwrap();
        assert_eq!(effective_sub_order_2d(&world, leaf), 10.0);
        world.entity_mut(root).remove::<RenderOrder2d>();
        assert_eq!(world.resource::<ActiveRenderOrders>().0, 0);
        assert_eq!(effective_sub_order_2d(&world, leaf), 0.0);
        world.run_system_cached(propagate_spatial).unwrap();
        assert!(world.get::<GlobalRenderOrder2d>(root).is_none());
        assert_eq!(world.resource::<DirtySpatial>().branches_visited, 0);
    }

    #[test]
    fn independent_passes_scan_only_columns_changed_since_shared_cursor() {
        let mut world = World::new();
        register_spatial(&mut world);
        let entities: Vec<_> = (0..128)
            .map(|_| world.spawn(Transform::IDENTITY).id())
            .collect();
        let mut post = nara_ecs::Schedule::default();
        post.add_systems(
            (
                propagate_spatial,
                (|dirty: Res<DirtySpatial>| assert_eq!(dirty.transform_rows_scanned, 128)),
                propagate_spatial,
                (|dirty: Res<DirtySpatial>| assert_eq!(dirty.transform_rows_scanned, 0)),
            )
                .chain(),
        );
        use nara_ecs::IntoScheduleConfigs as _;
        post.run(&mut world);
        world.get_mut::<Transform>(entities[0]).unwrap().translation = Vec3::X;
        post.run(&mut world);
        assert_eq!(
            world
                .get::<GlobalTransform>(entities[0])
                .unwrap()
                .translation(),
            Vec3::X
        );
    }

    #[test]
    fn explicit_subtree_leaves_unrelated_edits_pending() {
        let mut world = World::new();
        register_spatial(&mut world);
        let root = world.spawn((Transform::IDENTITY, Visibility::Visible)).id();
        let child = world
            .spawn((Transform::from_translation(Vec3::Y), ChildOf(root)))
            .id();
        let other = world.spawn(Transform::IDENTITY).id();
        world.run_system_cached(propagate_spatial).unwrap();
        world.get_mut::<Transform>(root).unwrap().translation = Vec3::X;
        *world.get_mut::<Visibility>(root).unwrap() = Visibility::Hidden;
        world.get_mut::<Transform>(other).unwrap().translation = Vec3::Z;
        propagate_dirty_entities(&mut world, &[child, root, Entity::PLACEHOLDER]).unwrap();
        let position = |world: &World, id| world.get::<GlobalTransform>(id).unwrap().translation();
        assert_eq!(position(&world, child), Vec3::X + Vec3::Y);
        assert!(!world.get::<InheritedVisibility>(child).unwrap().get());
        assert_eq!(position(&world, other), Vec3::ZERO);
        world.run_system_cached(propagate_spatial).unwrap();
        assert_eq!(position(&world, other), Vec3::Z);
    }
}
