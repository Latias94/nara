use nara_core::Affine3A;
use nara_ecs::{
    Commands, Component, DetectChanges, DetectChangesMut, Entity, Local, On, Or, Query, QueryState,
    Ref, Res, ResMut, Resource, SystemParam, With, Without, World,
    bevy_ecs::{
        change_detection::{ContiguousMut, ContiguousRef, Tick},
        entity::{EntityHashMap, EntityHashSet},
        lifecycle::{Insert, RemovedComponentReader, RemovedComponents},
        query::{ArchetypeFilter, QueryData, QueryFilter},
        system::{
            ParamSet, SystemAccess, SystemChangeTick, SystemMeta, SystemParamValidationError,
        },
        world::unsafe_world_cell::UnsafeWorldCell,
    },
    query_including_disabled,
};

use super::{
    ChildOf, Children, GlobalRenderOrder2d, GlobalTransform, InheritedVisibility, RenderOrder2d,
    SpatialAffineOverride, Transform, Visibility, render_order::ActiveRenderOrders,
};

#[cfg(not(target_arch = "wasm32"))]
const FLAT_ROOT_PAR_THRESHOLD: usize = 2_048;
const FLAT_ROOT_CHUNK_SIZE: usize = 512;
#[cfg(not(target_arch = "wasm32"))]
const TICK_SCAN_PAR_THRESHOLD: usize = 4_096;
const TICK_SCAN_CHUNK_SIZE: usize = 512;
#[cfg(not(target_arch = "wasm32"))]
const BRANCH_PAR_THRESHOLD: usize = 256;
const BRANCH_CHUNK_SIZE: usize = 64;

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

struct SpatialEdits<'w, 's, T: Component, F: QueryFilter = ()> {
    world: UnsafeWorldCell<'w>,
    state: &'s QueryState<(Entity, Ref<'static, T>), F>,
    now: Tick,
}

// SAFETY: The read-only query declares all component access. Changing its detection
// cursor does not change the data it can access.
unsafe impl<T: Component, F: QueryFilter + 'static> SystemParam for SpatialEdits<'_, '_, T, F> {
    type State = QueryState<(Entity, Ref<'static, T>), F>;
    type Item<'w, 's> = SpatialEdits<'w, 's, T, F>;

    fn init_state(world: &mut World) -> Self::State {
        query_including_disabled(world)
    }

    fn init_access(
        state: &Self::State,
        meta: &mut SystemMeta,
        access: &mut SystemAccess,
        world: &mut World,
    ) {
        Query::<(Entity, Ref<'static, T>), F>::init_access(state, meta, access, world);
    }

    unsafe fn get_param<'w, 's>(
        state: &'s mut Self::State,
        meta: &SystemMeta,
        world: UnsafeWorldCell<'w>,
        tick: Tick,
    ) -> Result<Self::Item<'w, 's>, SystemParamValidationError> {
        // SAFETY: This is the read-only query with the access and world declared above.
        unsafe { Query::<(Entity, Ref<'static, T>), F>::get_param(state, meta, world, tick)? };
        Ok(SpatialEdits {
            world,
            state,
            now: tick,
        })
    }
}

impl<T: Component, F: QueryFilter> SpatialEdits<'_, '_, T, F> {
    fn query(&self, since: Option<Tick>) -> EditQuery<'_, '_, T, F> {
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

struct SpatialFlatRoots<'w, 's> {
    world: UnsafeWorldCell<'w>,
    state: &'s QueryState<FlatRootData, FlatRootFilter>,
    now: Tick,
}

// SAFETY: The query declares full read/write component access for flat roots and
// hands out mutable query views only through `&mut self`.
unsafe impl SystemParam for SpatialFlatRoots<'_, '_> {
    type State = QueryState<FlatRootData, FlatRootFilter>;
    type Item<'w, 's> = SpatialFlatRoots<'w, 's>;

    fn init_state(world: &mut World) -> Self::State {
        query_including_disabled(world)
    }

    fn init_access(
        state: &Self::State,
        meta: &mut SystemMeta,
        access: &mut SystemAccess,
        world: &mut World,
    ) {
        Query::<FlatRootData, FlatRootFilter>::init_access(state, meta, access, world);
    }

    unsafe fn get_param<'w, 's>(
        state: &'s mut Self::State,
        meta: &SystemMeta,
        world: UnsafeWorldCell<'w>,
        tick: Tick,
    ) -> Result<Self::Item<'w, 's>, SystemParamValidationError> {
        // SAFETY: The caller supplies the world and access registered above.
        unsafe { Query::<FlatRootData, FlatRootFilter>::get_param(state, meta, world, tick)? };
        Ok(SpatialFlatRoots {
            world,
            state,
            now: tick,
        })
    }
}

impl SpatialFlatRoots<'_, '_> {
    fn query_mut(&mut self, since: Option<Tick>) -> Query<'_, '_, FlatRootData, FlatRootFilter> {
        // SAFETY: get_param updated this same world's archetypes and registered the
        // required read/write access; `&mut self` guarantees exclusive mutable access.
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
    transforms: SpatialEdits<'w, 's, Transform, NonFlatTransformFilter>,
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
    derived: ParamSet<
        'w,
        's,
        (
            SpatialQuery<'w, 's, DerivedSpatial>,
            SpatialFlatRoots<'w, 's>,
        ),
    >,
    dirty: ResMut<'w, DirtySpatial>,
    ticks: SystemChangeTick,
    work: Local<'s, PropagationWork>,
    commands: Commands<'w, 's>,
}

/// Publishes changed spatial branches. Relays inherit spatial values and cyclic branches keep
/// their previous results until their relationships are repaired.
pub fn propagate_spatial(spatial: SpatialPropagation) {
    propagate_spatial_inner(spatial, true);
}

fn propagate_spatial_inner(mut spatial: SpatialPropagation, allow_parallel: bool) {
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
    let mut scanned = 0usize;
    let mut flat_updated = 0usize;
    if !missed {
        let mut flat_roots = spatial.derived.p1();
        let mut flat_query = flat_roots.query_mut(since);
        let (flat_scanned, updated) =
            propagate_flat_roots(&mut flat_query, since, now, allow_parallel);
        scanned += flat_scanned;
        flat_updated = updated;
    }
    scanned += queue_changed(
        &spatial.transforms.query(since),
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
        &spatial.overrides.query(since),
        since,
        now,
        dirty,
        &mut spatial.work.scan_chunks,
        allow_parallel,
    );
    queue_changed(
        &spatial.visibility.query(since),
        since,
        now,
        dirty,
        &mut spatial.work.scan_chunks,
        allow_parallel,
    );
    let orders = active_orders.then(|| spatial.orders.query(since));
    if let Some(orders) = orders.as_ref() {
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
        spatial
            .work
            .find_branches(dirty, &spatial.nodes.0, orders.as_ref());
        dirty.clear();
    }
    for entity in &spatial.orphans.0 {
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
    apply_branches(spatial, true, true);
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

fn apply_branches(mut spatial: SpatialPropagation, explicit: bool, allow_parallel: bool) {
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
    let PropagationWork {
        branches,
        eval_chunks,
        ..
    } = &mut *spatial.work;
    if branches.is_empty() {
        return;
    }
    let chunk_count = branches.len().div_ceil(BRANCH_CHUNK_SIZE);
    if eval_chunks.len() < chunk_count {
        eval_chunks.resize_with(chunk_count, Default::default);
    }
    let nodes = &spatial.nodes.0;
    let orphans = &spatial.orphans.0;
    #[cfg(not(target_arch = "wasm32"))]
    let run_parallel = allow_parallel && branches.len() >= BRANCH_PAR_THRESHOLD;
    #[cfg(target_arch = "wasm32")]
    let run_parallel = {
        let _ = allow_parallel;
        false
    };

    if run_parallel {
        #[cfg(not(target_arch = "wasm32"))]
        nara_app::tasks::compute_pool().scope(|scope| {
            for (roots, chunk) in branches
                .chunks(BRANCH_CHUNK_SIZE)
                .zip(&mut eval_chunks[..chunk_count])
            {
                scope.spawn(async move {
                    evaluate_branch_chunk(
                        roots,
                        nodes,
                        orders,
                        orphans,
                        explicit,
                        &mut chunk.stack,
                        &mut chunk.out,
                    );
                });
            }
        });
    } else {
        for (roots, chunk) in branches
            .chunks(BRANCH_CHUNK_SIZE)
            .zip(&mut eval_chunks[..chunk_count])
        {
            evaluate_branch_chunk(
                roots,
                nodes,
                orders,
                orphans,
                explicit,
                &mut chunk.stack,
                &mut chunk.out,
            );
        }
    }

    let mut derived = spatial.derived.p0();
    for chunk in &mut eval_chunks[..chunk_count] {
        for node in chunk.out.drain(..) {
            #[cfg(test)]
            {
                state.branches_visited += 1;
            }
            state.invalid.remove(&node.entity);
            if node.remove_orphan {
                remove_orphan(&mut spatial.commands, node.entity);
            }
            if !node.found {
                continue;
            }
            if let Ok((global, visibility, global_order)) = derived.0.get_mut(node.entity) {
                if let Some(mut global) = global {
                    global.set_if_neq(node.global);
                }
                if let Some(mut visibility) = visibility {
                    visibility.set_if_neq(node.visibility);
                }
                if let (Some(mut global), Some(local_global)) = (global_order, node.global_order) {
                    global.set_if_neq(local_global);
                }
            }
        }
    }
    branches.clear();
}

#[derive(Clone, Copy)]
struct EvaluatedNode {
    entity: Entity,
    found: bool,
    global: GlobalTransform,
    visibility: InheritedVisibility,
    global_order: Option<GlobalRenderOrder2d>,
    remove_orphan: bool,
}

fn evaluate_branch_chunk(
    roots: &[(Entity, SpatialValue)],
    nodes: &Query<SpatialNode>,
    orders: Option<&EditQuery<RenderOrder2d>>,
    orphans: &Query<Entity, (With<GlobalRenderOrder2d>, Without<RenderOrder2d>)>,
    explicit: bool,
    stack: &mut Vec<(Entity, SpatialValue)>,
    out: &mut Vec<EvaluatedNode>,
) {
    stack.clear();
    out.clear();
    for &(root, parent) in roots {
        stack.push((root, parent));
        while let Some((entity, parent)) = stack.pop() {
            let Ok((_, children, transform, exact, visibility)) = nodes.get(entity) else {
                out.push(EvaluatedNode {
                    entity,
                    found: false,
                    global: GlobalTransform::IDENTITY,
                    visibility: InheritedVisibility::VISIBLE,
                    global_order: None,
                    remove_orphan: false,
                });
                continue;
            };
            let order = orders.and_then(|query| read_order(query, entity));
            let remove_orphan = explicit && order.is_none() && orphans.contains(entity);
            let current = parent.with_local(transform, exact, visibility, order);
            let global_order = order.map(|local| GlobalRenderOrder2d {
                layer: local.layer,
                sub_order: current.sub_order,
                y_sort_offset: local.y_sort_offset,
                sort_group: local.sort_group,
            });
            out.push(EvaluatedNode {
                entity,
                found: true,
                global: current.global,
                visibility: current.visibility,
                global_order,
                remove_orphan,
            });
            if let Some(children) = children {
                stack.extend(children.iter().map(|&child| (child, current)));
            }
        }
    }
}

#[derive(Clone, Copy, Default)]
struct FlatChunkResult {
    first_global_changed: Option<usize>,
    first_inherited_changed: Option<usize>,
    updated_rows: usize,
}

impl FlatChunkResult {
    fn merge(self, other: Self) -> Self {
        Self {
            first_global_changed: self.first_global_changed.or(other.first_global_changed),
            first_inherited_changed: self
                .first_inherited_changed
                .or(other.first_inherited_changed),
            updated_rows: self.updated_rows + other.updated_rows,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn update_flat_root_chunk(
    chunk_start: usize,
    transforms: &[Transform],
    transform_ticks: &[Tick],
    globals: &mut [GlobalTransform],
    global_changed_ticks: &mut [Tick],
    visibility: Option<&[Visibility]>,
    mut inherited: Option<(&mut [InheritedVisibility], &mut [Tick])>,
    since: Option<Tick>,
    now: Tick,
) -> FlatChunkResult {
    let mut result = FlatChunkResult::default();
    for local_i in 0..transforms.len() {
        let changed = transform_ticks[local_i];
        if !since.is_none_or(|since| changed.is_newer_than(since, now)) {
            continue;
        }
        result.updated_rows += 1;
        let new_global = GlobalTransform(transforms[local_i].affine());
        if globals[local_i] != new_global {
            globals[local_i] = new_global;
            global_changed_ticks[local_i] = now;
            if result.first_global_changed.is_none() {
                result.first_global_changed = Some(chunk_start + local_i);
            }
        }
        if let Some((inh_vals, inh_ticks)) = inherited.as_mut() {
            let new_vis = match visibility.map_or(Visibility::Inherited, |v| v[local_i]) {
                Visibility::Inherited | Visibility::Visible => InheritedVisibility::VISIBLE,
                Visibility::Hidden => InheritedVisibility::HIDDEN,
            };
            if inh_vals[local_i] != new_vis {
                inh_vals[local_i] = new_vis;
                inh_ticks[local_i] = now;
                if result.first_inherited_changed.is_none() {
                    result.first_inherited_changed = Some(chunk_start + local_i);
                }
            }
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn run_flat_root_table(
    transforms: &[Transform],
    transform_ticks: &[Tick],
    globals: &mut [GlobalTransform],
    global_changed_ticks: &mut [Tick],
    visibility: Option<&[Visibility]>,
    inherited: Option<(&mut [InheritedVisibility], &mut [Tick])>,
    since: Option<Tick>,
    now: Tick,
    allow_parallel: bool,
) -> FlatChunkResult {
    #[cfg(not(target_arch = "wasm32"))]
    if allow_parallel && transforms.len() >= FLAT_ROOT_PAR_THRESHOLD {
        let len = transforms.len();
        let chunk_count = len.div_ceil(FLAT_ROOT_CHUNK_SIZE);
        let mut results = vec![FlatChunkResult::default(); chunk_count];
        let mut inh_vals_chunks = inherited
            .as_ref()
            .map(|_| Vec::<&mut [InheritedVisibility]>::with_capacity(chunk_count));
        let mut inh_ticks_chunks = inherited
            .as_ref()
            .map(|_| Vec::<&mut [Tick]>::with_capacity(chunk_count));
        if let Some((vals, ticks)) = inherited {
            inh_vals_chunks
                .as_mut()
                .expect("allocated")
                .extend(vals.chunks_mut(FLAT_ROOT_CHUNK_SIZE));
            inh_ticks_chunks
                .as_mut()
                .expect("allocated")
                .extend(ticks.chunks_mut(FLAT_ROOT_CHUNK_SIZE));
        }
        let mut inh_vals_iter = inh_vals_chunks.map(IntoIterator::into_iter);
        let mut inh_ticks_iter = inh_ticks_chunks.map(IntoIterator::into_iter);
        nara_app::tasks::compute_pool().scope(|scope| {
            for (chunk_idx, (((t_chunk, tt_chunk), (g_chunk, gt_chunk)), result_slot)) in transforms
                .chunks(FLAT_ROOT_CHUNK_SIZE)
                .zip(transform_ticks.chunks(FLAT_ROOT_CHUNK_SIZE))
                .zip(
                    globals
                        .chunks_mut(FLAT_ROOT_CHUNK_SIZE)
                        .zip(global_changed_ticks.chunks_mut(FLAT_ROOT_CHUNK_SIZE)),
                )
                .zip(results.iter_mut())
                .enumerate()
            {
                let start = chunk_idx * FLAT_ROOT_CHUNK_SIZE;
                let end = start + t_chunk.len();
                let vis_chunk = visibility.map(|v| &v[start..end]);
                let inh_chunk = inh_vals_iter.as_mut().zip(inh_ticks_iter.as_mut()).map(
                    |(vals_it, ticks_it)| {
                        (
                            vals_it.next().expect("chunk aligned"),
                            ticks_it.next().expect("chunk aligned"),
                        )
                    },
                );
                scope.spawn(async move {
                    *result_slot = update_flat_root_chunk(
                        start, t_chunk, tt_chunk, g_chunk, gt_chunk, vis_chunk, inh_chunk, since,
                        now,
                    );
                });
            }
        });
        return results
            .into_iter()
            .fold(FlatChunkResult::default(), FlatChunkResult::merge);
    }
    #[cfg(target_arch = "wasm32")]
    let _ = allow_parallel;

    let mut summary = FlatChunkResult::default();
    let mut inh_rest = inherited;
    for (chunk_idx, ((t_chunk, tt_chunk), (g_chunk, gt_chunk))) in transforms
        .chunks(FLAT_ROOT_CHUNK_SIZE)
        .zip(transform_ticks.chunks(FLAT_ROOT_CHUNK_SIZE))
        .zip(
            globals
                .chunks_mut(FLAT_ROOT_CHUNK_SIZE)
                .zip(global_changed_ticks.chunks_mut(FLAT_ROOT_CHUNK_SIZE)),
        )
        .enumerate()
    {
        let start = chunk_idx * FLAT_ROOT_CHUNK_SIZE;
        let end = start + t_chunk.len();
        let vis_chunk = visibility.map(|v| &v[start..end]);
        let inh_chunk = inh_rest.take().map(|(vals, ticks)| {
            let (v_head, v_tail) = vals.split_at_mut(t_chunk.len());
            let (t_head, t_tail) = ticks.split_at_mut(t_chunk.len());
            inh_rest = Some((v_tail, t_tail));
            (v_head, t_head)
        });
        let chunk_res = update_flat_root_chunk(
            start, t_chunk, tt_chunk, g_chunk, gt_chunk, vis_chunk, inh_chunk, since, now,
        );
        summary = summary.merge(chunk_res);
    }
    summary
}

fn propagate_flat_roots(
    flat_roots: &mut Query<'_, '_, FlatRootData, FlatRootFilter>,
    since: Option<Tick>,
    now: Tick,
    allow_parallel: bool,
) -> (usize, usize) {
    let mut scanned = 0usize;
    let mut updated = 0usize;
    if let Ok(tables) = flat_roots.contiguous_iter_mut() {
        for (transforms, globals, visibility, inherited) in tables {
            let (transforms, transform_ticks) = ContiguousRef::split(transforms);
            if since.is_some() && transform_ticks.summary_tick_is_changed() == Some(false) {
                continue;
            }
            scanned += transforms.len();
            let transform_changed = transform_ticks.changed();
            let (global_vals, mut global_ticks) =
                ContiguousMut::bypass_change_detection_split(globals);
            let mut inherited_split = inherited.map(ContiguousMut::bypass_change_detection_split);

            let summary = {
                let global_changed = global_ticks.changed_mut();
                let inherited_slices = inherited_split
                    .as_mut()
                    .map(|(vals, ticks)| (&mut **vals, ticks.changed_mut()));
                run_flat_root_table(
                    transforms,
                    transform_changed,
                    global_vals,
                    global_changed,
                    visibility,
                    inherited_slices,
                    since,
                    now,
                    allow_parallel,
                )
            };
            updated += summary.updated_rows;
            if let Some(row) = summary.first_global_changed {
                global_ticks
                    .reborrow()
                    .slice(row as u32..row as u32 + 1)
                    .mark_all_as_changed();
            }
            if let (Some(row), Some((_, inh_ticks))) =
                (summary.first_inherited_changed, inherited_split.as_mut())
            {
                inh_ticks
                    .reborrow()
                    .slice(row as u32..row as u32 + 1)
                    .mark_all_as_changed();
            }
        }
    } else {
        for (transform, mut global, visibility, inherited) in flat_roots.iter_mut() {
            scanned += 1;
            if !since.is_none_or(|since| transform.last_changed().is_newer_than(since, now)) {
                continue;
            }
            updated += 1;
            global.set_if_neq(GlobalTransform(transform.affine()));
            if let Some(mut inherited) = inherited {
                let expected = match visibility.copied().unwrap_or_default() {
                    Visibility::Inherited | Visibility::Visible => InheritedVisibility::VISIBLE,
                    Visibility::Hidden => InheritedVisibility::HIDDEN,
                };
                inherited.set_if_neq(expected);
            }
        }
    }
    (scanned, updated)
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
struct EvalChunk {
    stack: Vec<(Entity, SpatialValue)>,
    out: Vec<EvaluatedNode>,
}

#[derive(Default)]
struct PropagationWork {
    ancestors: EntityHashMap<AncestorState>,
    path: Vec<AncestorLocal>,
    branches: Vec<(Entity, SpatialValue)>,
    invalid: Vec<Entity>,
    scan_chunks: Vec<Vec<Entity>>,
    eval_chunks: Vec<EvalChunk>,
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

    #[test]
    fn static_transform_partitions_table_scans_and_supports_live_edits_and_migration() {
        use super::super::StaticTransform;

        let mut world = World::new();
        register_spatial(&mut world);
        let statics: Vec<_> = (0..512)
            .map(|i| {
                world
                    .spawn((StaticTransform, Transform::from_xyz(i as f32, 0.0, 0.0)))
                    .id()
            })
            .collect();
        let dynamics: Vec<_> = (0..64)
            .map(|i| world.spawn(Transform::from_xyz(0.0, i as f32, 0.0)).id())
            .collect();

        let mut schedule = nara_ecs::Schedule::default();
        schedule.add_systems(propagate_spatial);

        // First scan touches both static and dynamic tables.
        schedule.run(&mut world);
        assert_eq!(world.resource::<DirtySpatial>().transform_rows_scanned, 576);
        assert_eq!(world.resource::<DirtySpatial>().flat_roots_updated, 576);

        // Idle repeat scan scans zero rows.
        schedule.run(&mut world);
        assert_eq!(world.resource::<DirtySpatial>().transform_rows_scanned, 0);
        assert_eq!(world.resource::<DirtySpatial>().flat_roots_updated, 0);

        // Mutating one dynamic row scans only the 64-row dynamic table, never the 512 static rows.
        world.get_mut::<Transform>(dynamics[0]).unwrap().translation = Vec3::new(0.0, 99.0, 0.0);
        schedule.run(&mut world);
        assert_eq!(world.resource::<DirtySpatial>().transform_rows_scanned, 64);
        assert_eq!(world.resource::<DirtySpatial>().flat_roots_updated, 1);
        assert_eq!(
            world
                .get::<GlobalTransform>(dynamics[0])
                .unwrap()
                .translation(),
            Vec3::new(0.0, 99.0, 0.0)
        );

        // Editing a static entity directly still propagates cleanly.
        world.get_mut::<Transform>(statics[7]).unwrap().translation = Vec3::new(77.0, 1.0, 2.0);
        schedule.run(&mut world);
        assert_eq!(world.resource::<DirtySpatial>().transform_rows_scanned, 512);
        assert_eq!(
            world
                .get::<GlobalTransform>(statics[7])
                .unwrap()
                .translation(),
            Vec3::new(77.0, 1.0, 2.0)
        );

        // Mutating Transform and migrating StaticTransform BEFORE propagate must not lose the edit.
        world.get_mut::<Transform>(dynamics[1]).unwrap().translation = Vec3::new(3.0, 4.0, 5.0);
        world.entity_mut(dynamics[1]).insert(StaticTransform);
        world.get_mut::<Transform>(statics[2]).unwrap().translation = Vec3::new(6.0, 7.0, 8.0);
        world.entity_mut(statics[2]).remove::<StaticTransform>();
        schedule.run(&mut world);
        assert_eq!(
            world
                .get::<GlobalTransform>(dynamics[1])
                .unwrap()
                .translation(),
            Vec3::new(3.0, 4.0, 5.0)
        );
        assert_eq!(
            world
                .get::<GlobalTransform>(statics[2])
                .unwrap()
                .translation(),
            Vec3::new(6.0, 7.0, 8.0)
        );
    }

    #[test]
    fn flat_root_fast_lane_preserves_set_if_neq_summary_tick_affine_override_and_disabled() {
        use glam::DAffine3;
        use nara_ecs::Disabled;

        let mut world = World::new();
        register_spatial(&mut world);
        let plain = world.spawn(Transform::from_xyz(1.0, 2.0, 3.0)).id();
        let disabled = world
            .spawn((Transform::from_xyz(4.0, 5.0, 6.0), Disabled))
            .id();
        let exact_override = DAffine3::from_translation(glam::DVec3::new(100.0, 200.0, 300.0));
        let overridden = world
            .spawn((
                Transform::from_xyz(1.0, 0.0, 0.0),
                SpatialAffineOverride(exact_override),
            ))
            .id();

        let mut schedule = nara_ecs::Schedule::default();
        schedule.add_systems(propagate_spatial);
        schedule.run(&mut world);

        assert_eq!(
            world.get::<GlobalTransform>(plain).unwrap().translation(),
            Vec3::new(1.0, 2.0, 3.0)
        );
        assert_eq!(
            world
                .get::<GlobalTransform>(disabled)
                .unwrap()
                .translation(),
            Vec3::new(4.0, 5.0, 6.0)
        );
        assert_eq!(
            world
                .get::<GlobalTransform>(overridden)
                .unwrap()
                .translation(),
            Vec3::new(100.0, 200.0, 300.0)
        );

        let global_id = world.component_id::<GlobalTransform>().unwrap();
        let plain_table = world.entity(plain).location().table_id;
        let tick_before = world
            .entity(plain)
            .get_ref::<GlobalTransform>()
            .unwrap()
            .last_changed();
        let summary_before = world.storages().tables[plain_table]
            .get_summary_tick(global_id)
            .unwrap()
            .get();

        // Touch Transform without changing its value: set_if_neq must not bump row or summary tick.
        let same = *world.get::<Transform>(plain).unwrap();
        *world.get_mut::<Transform>(plain).unwrap() = same;
        schedule.run(&mut world);
        assert_eq!(
            world
                .entity(plain)
                .get_ref::<GlobalTransform>()
                .unwrap()
                .last_changed(),
            tick_before
        );
        assert_eq!(
            world.storages().tables[plain_table]
                .get_summary_tick(global_id)
                .unwrap()
                .get(),
            summary_before
        );

        // Actual value change MUST advance both the row tick and the table summary_tick.
        world.get_mut::<Transform>(plain).unwrap().translation = Vec3::new(9.0, 8.0, 7.0);
        schedule.run(&mut world);
        let now = world.read_change_tick();
        assert!(
            world
                .entity(plain)
                .get_ref::<GlobalTransform>()
                .unwrap()
                .last_changed()
                .is_newer_than(tick_before, now)
        );
        assert!(
            world.storages().tables[plain_table]
                .get_summary_tick(global_id)
                .unwrap()
                .get()
                .is_newer_than(summary_before, now)
        );

        // Removing SpatialAffineOverride must fall back to Transform cleanly.
        world
            .entity_mut(overridden)
            .remove::<SpatialAffineOverride>();
        schedule.run(&mut world);
        assert_eq!(
            world
                .get::<GlobalTransform>(overridden)
                .unwrap()
                .translation(),
            Vec3::new(1.0, 0.0, 0.0)
        );
    }

    #[test]
    fn parallel_and_sequential_propagation_are_bit_identical_at_scale() {
        use super::super::StaticTransform;
        use nara_core::Quat;

        fn build_world() -> (World, Vec<Entity>, Vec<Entity>, Vec<Entity>) {
            let mut world = World::new();
            register_spatial(&mut world);
            let mut flat_dynamic = Vec::with_capacity(6_000);
            let mut flat_static = Vec::with_capacity(4_000);
            let mut hierarchy = Vec::with_capacity(1_536);

            for i in 0..6_000usize {
                let t = Transform::from_xyz(i as f32 * 0.25, (i % 17) as f32, -(i as f32) * 0.1)
                    .with_rotation(Quat::from_rotation_y((i as f32) * 0.013))
                    .with_scale(Vec3::new(1.0, 1.0 + (i % 5) as f32 * 0.1, 1.0));
                let e = if i % 7 == 0 {
                    world.spawn((t, Visibility::Hidden)).id()
                } else {
                    world.spawn(t).id()
                };
                flat_dynamic.push(e);
            }
            for i in 0..4_000usize {
                let t = Transform::from_xyz(-(i as f32), 2.0, i as f32 * 0.5);
                flat_static.push(world.spawn((StaticTransform, t)).id());
            }
            for i in 0..512usize {
                let root = world
                    .spawn((
                        Transform::from_xyz(i as f32 * 2.0, 1.0, -3.0)
                            .with_rotation(Quat::from_rotation_z((i as f32) * 0.02)),
                        if i % 5 == 0 {
                            Visibility::Hidden
                        } else {
                            Visibility::Visible
                        },
                        RenderOrder2d {
                            layer: (i % 3) as i32,
                            sub_order: (i as f32) * 0.5,
                            ..Default::default()
                        },
                    ))
                    .id();
                let mid = world
                    .spawn((
                        ChildOf(root),
                        Transform::from_xyz(0.5, -1.5, 0.25)
                            .with_rotation(Quat::from_rotation_x(0.3)),
                        Visibility::Inherited,
                        RenderOrder2d {
                            layer: 1,
                            sub_order: 2.0,
                            ..Default::default()
                        },
                    ))
                    .id();
                let leaf = world
                    .spawn((
                        ChildOf(mid),
                        Transform::from_xyz(0.0, 0.75, 1.25).with_scale(Vec3::splat(1.5)),
                        Visibility::Inherited,
                        RenderOrder2d {
                            layer: 1,
                            sub_order: 0.25,
                            ..Default::default()
                        },
                    ))
                    .id();
                hierarchy.extend([root, mid, leaf]);
            }
            (world, flat_dynamic, flat_static, hierarchy)
        }

        let (mut seq_world, seq_dyn, seq_stat, seq_hier) = build_world();
        let (mut par_world, par_dyn, par_stat, par_hier) = build_world();

        let mut seq_sched = nara_ecs::Schedule::default();
        seq_sched.add_systems(|spatial: SpatialPropagation| {
            propagate_spatial_inner(spatial, false);
        });
        let mut par_sched = nara_ecs::Schedule::default();
        par_sched.add_systems(propagate_spatial);

        let assert_worlds_bit_identical = |a: &World, b: &World, ea: &[Entity], eb: &[Entity]| {
            assert_eq!(ea.len(), eb.len());
            for (&lhs, &rhs) in ea.iter().zip(eb.iter()) {
                let ga = a
                    .get::<GlobalTransform>(lhs)
                    .unwrap()
                    .affine()
                    .to_cols_array();
                let gb = b
                    .get::<GlobalTransform>(rhs)
                    .unwrap()
                    .affine()
                    .to_cols_array();
                assert_eq!(ga.map(f32::to_bits), gb.map(f32::to_bits));
                assert_eq!(
                    a.get::<InheritedVisibility>(lhs).copied(),
                    b.get::<InheritedVisibility>(rhs).copied()
                );
                assert_eq!(
                    a.get::<GlobalRenderOrder2d>(lhs).copied(),
                    b.get::<GlobalRenderOrder2d>(rhs).copied()
                );
            }
        };

        // Pass 1: cold propagation.
        let t0 = std::time::Instant::now();
        seq_sched.run(&mut seq_world);
        let seq_cold = t0.elapsed();
        let t1 = std::time::Instant::now();
        par_sched.run(&mut par_world);
        let par_cold = t1.elapsed();
        assert_worlds_bit_identical(&seq_world, &par_world, &seq_dyn, &par_dyn);
        assert_worlds_bit_identical(&seq_world, &par_world, &seq_stat, &par_stat);
        assert_worlds_bit_identical(&seq_world, &par_world, &seq_hier, &par_hier);

        // Pass 2: mutate every dynamic flat root and every hierarchy root.
        for (&s, &p) in seq_dyn.iter().zip(&par_dyn) {
            seq_world.get_mut::<Transform>(s).unwrap().translation.x += 1.25;
            par_world.get_mut::<Transform>(p).unwrap().translation.x += 1.25;
        }
        for i in (0..seq_hier.len()).step_by(3) {
            seq_world
                .get_mut::<Transform>(seq_hier[i])
                .unwrap()
                .translation
                .y -= 2.5;
            par_world
                .get_mut::<Transform>(par_hier[i])
                .unwrap()
                .translation
                .y -= 2.5;
            seq_world
                .get_mut::<RenderOrder2d>(seq_hier[i])
                .unwrap()
                .sub_order += 3.0;
            par_world
                .get_mut::<RenderOrder2d>(par_hier[i])
                .unwrap()
                .sub_order += 3.0;
        }
        let t2 = std::time::Instant::now();
        seq_sched.run(&mut seq_world);
        let seq_dyn_elapsed = t2.elapsed();
        let t3 = std::time::Instant::now();
        par_sched.run(&mut par_world);
        let par_dyn_elapsed = t3.elapsed();
        assert_worlds_bit_identical(&seq_world, &par_world, &seq_dyn, &par_dyn);
        assert_worlds_bit_identical(&seq_world, &par_world, &seq_stat, &par_stat);
        assert_worlds_bit_identical(&seq_world, &par_world, &seq_hier, &par_hier);
        eprintln!(
            "propagation_parity(11.5k): cold seq={seq_cold:?} par={par_cold:?}; dyn_move seq={seq_dyn_elapsed:?} par={par_dyn_elapsed:?}"
        );
    }
}
