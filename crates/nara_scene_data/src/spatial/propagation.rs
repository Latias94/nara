use nara_core::Affine3A;
use nara_ecs::{
    Commands, Component, DetectChanges, DetectChangesMut, Entity, Local, On, Or, Query, Ref, Res,
    ResMut, Resource, SystemParam, With, Without, World,
    bevy_ecs::{
        change_detection::{ContiguousRef, Tick},
        entity::EntityHashSet,
        entity_disabling::DefaultQueryFilters,
        lifecycle::{Insert, RemovedComponentReader, RemovedComponents},
        query::ArchetypeFilter,
        system::{ParamSet, SystemChangeTick, SystemState},
        world::FromWorld,
    },
    query_including_disabled,
};

use super::{
    ChildOf, Children, GlobalRenderOrder2d, GlobalTransform, InheritedVisibility, RenderOrder2d,
    SpatialAffineOverride, Transform, Visibility, render_order::ActiveRenderOrders,
};

mod branches;
mod flat_roots;
use branches::{PropagationWork, apply_branches, explicit_branches, remove_orphan};
use flat_roots::propagate_flat_roots;

#[cfg(not(target_arch = "wasm32"))]
const TICK_SCAN_PAR_THRESHOLD: usize = 4_096;
const TICK_SCAN_CHUNK_SIZE: usize = 512;

/// Installs the shared change cursors. Repeated registration is safe.
pub fn register_spatial(world: &mut World) {
    if !world.contains_resource::<DirtySpatial>() {
        reset_spatial_cursors(world);
        world.add_observer(
            |inserted: On<Insert<ChildOf>>, mut dirty: ResMut<DirtySpatial>| {
                dirty.entities.insert(inserted.entity);
            },
        );
    }
    if !world.contains_resource::<ActiveRenderOrders>() {
        let count = count_active_render_orders(world);
        world.insert_resource(ActiveRenderOrders(count));
    }
}

/// Discard forward change cursors without reinstalling hierarchy observers.
pub(super) fn restore_spatial(world: &mut World) -> Result<(), nara_ecs::error::BevyError> {
    reset_spatial_cursors(world);
    let count = count_active_render_orders(world);
    world.insert_resource(ActiveRenderOrders(count));
    world.run_system_cached(propagate_spatial)?;
    Ok(())
}

fn count_active_render_orders(world: &mut World) -> usize {
    let mut orders = query_including_disabled::<Entity, With<RenderOrder2d>>(world);
    orders.iter(world).len()
}

fn reset_spatial_cursors(world: &mut World) {
    let mut parents = query_including_disabled::<Entity, With<ChildOf>>(world);
    world.insert_resource(DirtySpatial {
        entities: parents.iter(world).collect(),
        ..Default::default()
    });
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

type FlatRootData = (
    Ref<'static, Transform>,
    &'static mut GlobalTransform,
    Option<&'static Visibility>,
    Option<&'static mut InheritedVisibility>,
);

type FlatRootFilter = (
    Without<ChildOf>,
    Without<Children>,
    Without<SpatialAffineOverride>,
    Without<RenderOrder2d>,
);

type NonFlatTransformFilter = Or<(
    With<ChildOf>,
    With<Children>,
    With<SpatialAffineOverride>,
    With<RenderOrder2d>,
    Without<GlobalTransform>,
)>;

/// Cached system state lets each caller use the same change cursor. Initialize queries
/// once with disabling filters suspended so custom disabled branches also propagate.
#[derive(SystemParam)]
pub struct SpatialPropagation<'w, 's> {
    world: &'w mut World,
    pass: Local<'s, SpatialPass>,
}

struct SpatialPass(SystemState<SpatialQueries<'static, 'static>>);

impl FromWorld for SpatialPass {
    fn from_world(world: &mut World) -> Self {
        if world.contains_resource::<DefaultQueryFilters>() {
            world.resource_scope::<DefaultQueryFilters, _>(|world, _| Self(SystemState::new(world)))
        } else {
            Self(SystemState::new(world))
        }
    }
}

impl SpatialPropagation<'_, '_> {
    fn run(mut self, apply: impl FnOnce(SpatialQueries)) {
        register_spatial(self.world);
        let state = &mut self.pass.0;
        let since = self.world.resource::<DirtySpatial>().last_pass;
        state.meta_mut().set_last_run(since.unwrap_or_default());
        let queries = state
            .get_mut(self.world)
            .expect("spatial propagation parameters must be valid after registration");
        apply(queries);
        state.apply(self.world);
    }
}

#[derive(SystemParam)]
struct SpatialQueries<'w, 's> {
    transforms: EditQuery<'w, 's, Transform, NonFlatTransformFilter>,
    overrides: EditQuery<'w, 's, SpatialAffineOverride>,
    visibility: EditQuery<'w, 's, Visibility>,
    orders: EditQuery<'w, 's, RenderOrder2d>,
    active_orders: Res<'w, ActiveRenderOrders>,
    orphans: Query<'w, 's, Entity, (With<GlobalRenderOrder2d>, Without<RenderOrder2d>)>,
    removed_transforms: RemovedComponents<'w, 's, Transform>,
    removed_overrides: RemovedComponents<'w, 's, SpatialAffineOverride>,
    removed_visibility: RemovedComponents<'w, 's, Visibility>,
    removed_parents: RemovedComponents<'w, 's, ChildOf>,
    removed_orders: RemovedComponents<'w, 's, RenderOrder2d>,
    outputs: SpatialOutputs<'w, 's>,
    nodes: Query<'w, 's, SpatialNode>,
    derived: ParamSet<
        'w,
        's,
        (
            Query<'w, 's, DerivedSpatial>,
            Query<'w, 's, FlatRootData, FlatRootFilter>,
        ),
    >,
    dirty: ResMut<'w, DirtySpatial>,
    ticks: SystemChangeTick,
    work: Local<'s, PropagationWork>,
    commands: Commands<'w, 's>,
}

/// Publishes changed spatial branches. Relays inherit spatial values and cyclic or dangling
/// branches keep their previous results until their relationships are repaired.
pub fn propagate_spatial(spatial: SpatialPropagation) {
    propagate_spatial_inner(spatial, true);
}

fn propagate_spatial_inner(spatial: SpatialPropagation, allow_parallel: bool) {
    spatial.run(|queries| publish_changes(queries, allow_parallel));
}

fn publish_changes(mut spatial: SpatialQueries, allow_parallel: bool) {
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
        dirty.extend(spatial.outputs.iter());
    }
    let since = state.last_pass.replace(now);
    let mut scanned = 0usize;
    let mut flat_updated = 0usize;
    if !missed {
        let mut flat_roots = spatial.derived.p1();
        let (flat_scanned, updated) =
            propagate_flat_roots(&mut flat_roots, since, now, allow_parallel);
        scanned += flat_scanned;
        flat_updated = updated;
    }
    scanned += queue_changed(
        &spatial.transforms,
        since,
        now,
        dirty,
        &mut spatial.work.scan_chunks,
        allow_parallel,
    );
    #[cfg(test)]
    {
        state.transform_rows_scanned = scanned;
        state.flat_roots_updated = flat_updated;
    }
    let _ = (scanned, flat_updated);
    queue_changed(
        &spatial.overrides,
        since,
        now,
        dirty,
        &mut spatial.work.scan_chunks,
        allow_parallel,
    );
    queue_changed(
        &spatial.visibility,
        since,
        now,
        dirty,
        &mut spatial.work.scan_chunks,
        allow_parallel,
    );
    let orders = active_orders.then_some(&spatial.orders);
    if let Some(orders) = orders {
        queue_changed(
            orders,
            since,
            now,
            dirty,
            &mut spatial.work.scan_chunks,
            allow_parallel,
        );
    }
    if !dirty.is_empty() {
        spatial.work.find_branches(dirty, &spatial.nodes, orders);
        dirty.clear();
    }
    for entity in &spatial.orphans {
        remove_orphan(&mut spatial.commands, entity);
    }
    apply_branches(spatial, false, allow_parallel);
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
    #[cfg(test)]
    flat_roots_updated: usize,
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

type SpatialOutputs<'w, 's> = Query<
    'w,
    's,
    Entity,
    Or<(
        With<GlobalTransform>,
        With<InheritedVisibility>,
        With<GlobalRenderOrder2d>,
    )>,
>;
type EditQuery<'w, 's, T, F = ()> = Query<'w, 's, (Entity, Ref<'static, T>), F>;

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

fn scan_changed_chunk(
    entities: &[Entity],
    changed_ticks: &[Tick],
    since: Option<Tick>,
    now: Tick,
    out: &mut Vec<Entity>,
) {
    out.clear();
    for (&entity, &changed) in entities.iter().zip(changed_ticks) {
        if since.is_none_or(|since| changed.is_newer_than(since, now)) {
            out.push(entity);
        }
    }
}

fn queue_changed<T: Component, F: ArchetypeFilter>(
    query: &EditQuery<T, F>,
    since: Option<Tick>,
    now: Tick,
    dirty: &mut EntityHashSet,
    scan_chunks: &mut Vec<Vec<Entity>>,
    allow_parallel: bool,
) -> usize {
    let mut scanned = 0;

    if let Ok(tables) = query.contiguous_iter() {
        for (entities, values) in tables {
            let (_, ticks) = ContiguousRef::split(values);
            if since.is_some() && ticks.summary_tick_is_changed() == Some(false) {
                continue;
            }
            scanned += entities.len();
            let changed_ticks = ticks.changed();
            #[cfg(not(target_arch = "wasm32"))]
            if allow_parallel && entities.len() >= TICK_SCAN_PAR_THRESHOLD {
                let chunk_count = entities.len().div_ceil(TICK_SCAN_CHUNK_SIZE);
                if scan_chunks.len() < chunk_count {
                    scan_chunks.resize_with(chunk_count, Vec::new);
                }
                nara_app::tasks::compute_pool().scope(|scope| {
                    for ((e_chunk, t_chunk), out) in entities
                        .chunks(TICK_SCAN_CHUNK_SIZE)
                        .zip(changed_ticks.chunks(TICK_SCAN_CHUNK_SIZE))
                        .zip(&mut scan_chunks[..chunk_count])
                    {
                        scope.spawn(async move {
                            scan_changed_chunk(e_chunk, t_chunk, since, now, out);
                        });
                    }
                });
                for out in &mut scan_chunks[..chunk_count] {
                    dirty.extend(out.drain(..));
                }
                continue;
            }
            #[cfg(target_arch = "wasm32")]
            let _ = allow_parallel;
            if scan_chunks.is_empty() {
                scan_chunks.push(Vec::new());
            }
            let out = &mut scan_chunks[0];
            for (e_chunk, t_chunk) in entities
                .chunks(TICK_SCAN_CHUNK_SIZE)
                .zip(changed_ticks.chunks(TICK_SCAN_CHUNK_SIZE))
            {
                scan_changed_chunk(e_chunk, t_chunk, since, now, out);
                dirty.extend(out.drain(..));
            }
        }
    } else {
        for (entity, value) in query.iter() {
            scanned += 1;
            if since.is_none_or(|since| value.last_changed().is_newer_than(since, now)) {
                dirty.insert(entity);
            }
        }
    }
    scanned
}

#[cfg(test)]
mod tests;
