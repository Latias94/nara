use super::*;

#[derive(Clone, Copy)]
pub(super) struct Demand {
    pub(super) pinned: bool,
    priority: i32,
    distance2: f64,
}

impl Demand {
    pub(super) fn speculative(self) -> bool {
        !self.pinned && self.distance2 != 0.0
    }

    pub(super) fn order(self, other: Self, level: MemoryPressureLevel) -> std::cmp::Ordering {
        // Preserve authored ordering at nominal pressure. Prioritize actual coverage
        // before reserving marginal costs for speculative cells under pressure.
        if level != MemoryPressureLevel::Nominal && self.speculative() != other.speculative() {
            return self.speculative().cmp(&other.speculative());
        }
        other
            .pinned
            .cmp(&self.pinned)
            .then_with(|| other.priority.cmp(&self.priority))
            .then_with(|| self.distance2.total_cmp(&other.distance2))
    }
}

type GridInputs<'w, 's> = (
    WorldId,
    Res<'w, WorldPartitionGrid>,
    Query<
        'w,
        's,
        (
            Entity,
            Ref<'static, WorldPartitionGridSource>,
            Option<&'static crate::EntityIdentity>,
        ),
    >,
    Option<Res<'w, WorldPartitionBudget>>,
    Option<Res<'w, nara_asset::MemoryLedgerResource>>,
);

#[derive(Default)]
pub(super) struct CachedDemand {
    sources: Vec<Source>,
    source_scratch: Vec<Source>,
    origin: WorldOriginOffset3d,
    radii: [u32; 2],
    volumes: Vec<(Entity, bool)>,
    pinned_volumes: BTreeSet<Entity>,
    pub(super) desired: BTreeMap<RegionId, Demand>,
    pub(super) ordered: Vec<(RegionId, Demand)>,
    residency_changed: bool,
    // A handoff retains the published layer while the other region prepares off-world.
    waiting: BTreeSet<(RegionId, RegionId)>,
    paired: BTreeSet<RegionId>,
    pub(super) pressure: MemoryPressureLevel,
    #[cfg(test)]
    pub(super) visited_cells: usize,
}

impl CachedDemand {
    fn evaluate(
        &mut self,
        grid: &WorldPartitionGrid,
        index: &PartitionIndex,
        chunks: &BTreeMap<RegionId, Chunk>,
        volumes: &Volumes<'_, '_>,
        roots: &mut SpatialRoots,
        manager: &SceneManager,
    ) {
        self.desired.clear();
        #[cfg(test)]
        {
            self.visited_cells = 0;
        }
        if grid.has_valid_distances() {
            let margin = f64::from(grid.unload_radius) - f64::from(grid.load_radius);
            for source in &self.sources {
                let load2 = source.radius * source.radius;
                index.visit_in_radius(
                    source.position,
                    source.radius + margin,
                    #[cfg(test)]
                    &mut self.visited_cells,
                    |row, distance2| {
                        let Some(cell) = grid.cells.get(row) else {
                            return;
                        };
                        let owner = index.owner(cell.scene);
                        if distance2 > load2 && !chunks.contains_key(&owner) {
                            return;
                        }
                        let demand = Demand {
                            pinned: false,
                            priority: cell.priority,
                            distance2,
                        };
                        let best = self.desired.entry(owner).or_insert(demand);
                        if demand.order(*best, self.pressure).is_lt() {
                            *best = demand;
                        }
                    },
                );
            }
        }

        let mut pinned_volumes = BTreeSet::new();
        self.volumes.clear();
        for (entity, volume, pose) in volumes {
            let exempt = roots.is_exempt(entity);
            self.volumes.push((entity, exempt));
            let margin = if self.pinned_volumes.contains(&entity) && volume.exit_margin.is_finite()
            {
                f64::from(volume.exit_margin.max(0.0))
            } else {
                0.0
            };
            let center = streaming_position(self.origin, pose.translation(), exempt);
            if overlaps_volume(&self.sources, &volume, &pose, center, margin) {
                pinned_volumes.insert(entity);
                for &scene in &volume.scenes {
                    self.desired.insert(
                        index.owner(scene),
                        Demand {
                            pinned: true,
                            priority: 0,
                            distance2: 0.0,
                        },
                    );
                }
            }
        }
        self.pinned_volumes = pinned_volumes;
        self.waiting.clear();
        self.paired.clear();
        for (&scene, children) in &index.proxy_children {
            let proxy = index.owner(scene);
            let details = children.iter().map(|&child| index.owner(child));
            self.paired.insert(proxy);
            self.paired.extend(details.clone());
            let coverage = Demand {
                pinned: false,
                priority: i32::MIN,
                distance2: 0.0,
            };
            // Decide once for the cluster so a distant sibling cannot request its proxy.
            let wanted = details.clone().filter(|r| self.desired.contains_key(r));
            if wanted.clone().next().is_some() {
                if ready(chunks, manager, proxy)
                    && !wanted.clone().any(|r| ready(chunks, manager, r))
                {
                    self.waiting.extend(wanted.map(|r| (r, proxy)));
                    self.desired.entry(proxy).or_insert(coverage);
                } else {
                    self.desired.remove(&proxy);
                }
            } else if !self.sources.is_empty() && grid.has_valid_distances() {
                let mut replacement = false;
                if self.pressure != MemoryPressureLevel::Critical && !ready(chunks, manager, proxy)
                {
                    for old in details.filter(|&r| ready(chunks, manager, r)) {
                        self.waiting.insert((proxy, old));
                        self.desired.insert(old, coverage);
                        replacement = true;
                    }
                }
                // Required coverage passes byte admission while the outgoing layer
                // still consumes its full reservation.
                self.desired.entry(proxy).or_insert(if replacement {
                    coverage
                } else {
                    Demand {
                        distance2: f64::INFINITY,
                        ..coverage
                    }
                });
            }
        }
        self.ordered.clear();
        self.ordered
            .extend(self.desired.iter().map(|(&scene, &demand)| (scene, demand)));
        self.ordered.sort_unstable_by(|(a, lhs), (b, rhs)| {
            lhs.order(*rhs, self.pressure).then_with(|| a.cmp(b))
        });
    }

    // Observe existing requests independently of admission. This also runs while
    // paused, without advancing spatial demand, activation or retry work.
    fn settle_chunks(
        &mut self,
        chunks: &mut BTreeMap<RegionId, Chunk>,
        manager: &mut SceneManager,
        accounting: &mut accounting::Accounting,
        cache: &mut PartitionCache,
        frame: u64,
    ) -> usize {
        let previous_chunks = chunks.len();
        let mut lost_activation = false;
        let mut preloads = 0;
        chunks.retain(|scene, chunk| {
            if !self.desired.contains_key(scene) {
                // Remember a late completion even on the frame of a teleport.
                cache.revisions.entry(scene.scene).or_default().last_request = frame;
                chunk.release(manager);
                cache
                    .tracker
                    .set_pinned(AssetProductRef::primary(scene.scene), false);
                return false;
            }
            match chunk.phase {
                ChunkPhase::Preloading(preload) => match manager.preload_progress(preload) {
                    Some(SceneLoadProgress::Failed(_)) => {
                        accounting.dirty = true;
                        chunk.back_off(frame, manager.take_failed_preload_inputs(preload));
                    }
                    Some(SceneLoadProgress::Stale) | None => {
                        manager.cancel_preload(preload);
                        return false;
                    }
                    _ => {}
                },
                ChunkPhase::Activating(instance) => match manager.state(instance) {
                    Some(SceneLoadState::Failed(_)) => {
                        accounting.dirty = true;
                        lost_activation = true;
                        chunk.back_off(frame, manager.take_failed_activation_inputs(instance));
                    }
                    Some(SceneLoadState::Ready) => chunk.failures = 0,
                    None => {
                        lost_activation = true;
                        return false;
                    }
                    _ => {}
                },
                ChunkPhase::Backoff { .. } => {}
            }
            preloads += usize::from(matches!(chunk.phase, ChunkPhase::Preloading(_)));
            true
        });
        let removed = chunks.len() != previous_chunks;
        self.residency_changed |= removed;
        accounting.dirty |= removed;
        if lost_activation && self.pressure == MemoryPressureLevel::Critical {
            self.prune_speculation(chunks);
        }
        preloads
    }

    // Only live activations may keep speculative demand under critical pressure.
    // Recheck after observing failures, even if the source and grid did not move.
    fn prune_speculation(&mut self, chunks: &BTreeMap<RegionId, Chunk>) {
        self.desired.retain(|region, demand| {
            !demand.speculative()
                || chunks
                    .get(region)
                    .is_some_and(|chunk| matches!(chunk.phase, ChunkPhase::Activating(_)))
        });
        self.ordered
            .retain(|(region, _)| self.desired.contains_key(region));
    }
}

// Finish committed swaps on every display frame without advancing the preload budget.
pub(super) fn retire_superseded(
    world_id: WorldId,
    mut manager: ResMut<SceneManager>,
    mut state: ResMut<WorldPartitionState>,
    mut commands: nara_ecs::Commands,
) {
    let state = &mut *state;
    if state.world_id != Some(world_id) {
        return;
    }
    for &(target, old) in &state.demand.waiting {
        if ready(&state.chunks, &manager, target)
            && let Some(chunk) = state.chunks.remove(&old)
        {
            disable(&chunk, &manager, &mut commands);
            chunk.release(&mut manager);
            state
                .cache
                .revisions
                .entry(old.scene)
                .or_default()
                .last_request = state.frame;
            state
                .cache
                .tracker
                .set_pinned(AssetProductRef::primary(old.scene), false);
            state.demand.desired.remove(&old);
            state.demand.residency_changed = true;
            state.accounting.dirty = true;
        }
    }
}

fn disable(chunk: &Chunk, manager: &SceneManager, commands: &mut nara_ecs::Commands) {
    if let ChunkPhase::Activating(instance) = chunk.phase
        && let Some(entities) = manager.entities(instance)
    {
        for &entity in entities.values() {
            commands.entity(entity).try_insert(nara_ecs::Disabled);
        }
    }
}

pub(super) fn release_while_paused(
    world_id: WorldId,
    ledger: Option<Res<nara_asset::MemoryLedgerResource>>,
    mut manager: ResMut<SceneManager>,
    mut state: ResMut<WorldPartitionState>,
) {
    // reset() clears spatial ownership but keeps cache candidates for this world.
    if state.cache.owner != Some(world_id) {
        return;
    }
    let state = &mut *state;
    state.frame = state.frame.saturating_add(1);
    let pressure = crate::runtime::cpu_pressure(ledger.as_deref());
    if pressure != state.demand.pressure {
        state.demand.pressure = pressure;
        state.demand.residency_changed = true;
        if pressure == MemoryPressureLevel::Critical {
            state.demand.prune_speculation(&state.chunks);
        }
    }
    state.demand.settle_chunks(
        &mut state.chunks,
        &mut manager,
        &mut state.accounting,
        &mut state.cache,
        state.frame,
    );
}

fn ready(chunks: &BTreeMap<RegionId, Chunk>, manager: &SceneManager, region: RegionId) -> bool {
    matches!(chunks.get(&region).map(|c| &c.phase), Some(ChunkPhase::Activating(id)) if manager.ready_region_activation(*id).is_some())
}

pub(super) fn stream_chunks(
    (world_id, grid, authored, budget, ledger): GridInputs,
    (origin, mut roots): (Res<WorldOriginOffset3d>, SpatialRoots),
    sources: Query<(Entity, &StreamingSource3d, &GlobalTransform)>,
    volumes: Volumes,
    mut manager: ResMut<SceneManager>,
    mut state: ResMut<WorldPartitionState>,
    (server, asset_states, mut commands): (
        Res<AssetServer>,
        Res<AssetStates>,
        nara_ecs::prelude::Commands,
    ),
) {
    if state.world_id != Some(world_id) {
        if state.world_id.is_some() {
            // Residency handles belong to the previous world's scene manager.
            state.chunks.clear();
            state.accounting = accounting::Accounting::default();
        }
        if state.cache.owner != Some(world_id) {
            state.index = PartitionIndex::default();
            state.cache = PartitionCache {
                owner: Some(world_id),
                ..Default::default()
            };
            state.frame = 0;
        }
        state.world_id = Some(world_id);
        state.last_grid_tick = None;
        state.last_authored = None;
        state.demand = CachedDemand::default();
    }
    let state = &mut *state;
    let WorldPartitionState {
        accounting,
        chunks,
        cache,
        last_grid_tick,
        last_authored,
        index,
        demand,
        frame,
        ..
    } = state;
    *frame = frame.saturating_add(1);
    let frame = *frame;
    let (grid, grid_changed) = if let Some((entity, source, _)) = authored
        .iter()
        .min_by_key(|(id, _, identity)| (crate::EntityOrderKey::new(*id, *identity), *id))
    {
        let tick = source.last_changed();
        let changed = last_authored
            .as_ref()
            .is_none_or(|(last, revision, _)| *last != entity || *revision != tick);
        if changed {
            *last_authored = None;
        }
        let (_, _, cached) =
            last_authored.get_or_insert_with(|| (entity, tick, WorldPartitionGrid::from(&*source)));
        (&*cached, changed)
    } else {
        let authored_removed = last_authored.take().is_some();
        let tick = grid.last_changed();
        let changed = last_grid_tick.replace(tick) != Some(tick);
        (&*grid, authored_removed || changed)
    };
    let geometry_changed = grid_changed
        && index.update(
            grid,
            #[cfg(test)]
            &mut state.index_cell_comparisons,
        );
    #[cfg(test)]
    if geometry_changed {
        state.index_build_count += 1;
    }

    demand.source_scratch.clear();
    demand
        .source_scratch
        .extend(sources.iter().filter_map(|(entity, source, pose)| {
            let exempt = roots.is_exempt(entity);
            let position = streaming_position(*origin, pose.translation(), exempt);
            let radius = source
                .radius_override
                .filter(|radius| radius.is_finite() && *radius >= 0.0)
                .unwrap_or(grid.load_radius.max(0.0));
            position.into_iter().all(f64::is_finite).then_some(Source {
                entity,
                exempt,
                position,
                radius: f64::from(radius),
            })
        }));
    let volumes_unchanged = {
        let mut cached = demand.volumes.iter().copied();
        volumes.iter().all(|(entity, volume, pose)| {
            cached.next() == Some((entity, roots.is_exempt(entity)))
                && !volume.is_changed()
                && !pose.is_changed()
        }) && cached.next().is_none()
    };
    let radii = [grid.load_radius, grid.unload_radius].map(f32::to_bits);
    let pressure = crate::runtime::cpu_pressure(ledger.as_deref());
    if geometry_changed
        || pressure != demand.pressure
        || demand
            .waiting
            .iter()
            .any(|&(region, _)| ready(chunks, &manager, region))
        || demand.residency_changed
        || demand.origin != *origin
        || demand.radii != radii
        || !volumes_unchanged
        || demand.sources != demand.source_scratch
    {
        demand.pressure = pressure;
        demand.origin = *origin;
        demand.radii = radii;
        std::mem::swap(&mut demand.sources, &mut demand.source_scratch);
        demand.evaluate(grid, index, chunks, &volumes, &mut roots, &manager);
        demand.residency_changed = false;
        if pressure == MemoryPressureLevel::Critical {
            demand.prune_speculation(chunks);
        }
    }

    accounting.dirty |= !chunks.is_empty() && (server.is_changed() || asset_states.is_changed());
    // SceneManager queues budgeted teardown. Remove the outgoing representation
    // from ordinary ECS queries before extraction, including a completion that
    // arrived on the very update in which the source reversed direction.
    for region in &demand.paired {
        if !demand.desired.contains_key(region)
            && let Some(chunk) = chunks.get(region)
        {
            disable(chunk, &manager, &mut commands);
        }
    }
    let mut preloads = demand.settle_chunks(chunks, &mut manager, accounting, cache, frame);
    let retry = |chunk: &Chunk| {
        let ChunkPhase::Backoff { retry_at, inputs } = &chunk.phase else {
            return None;
        };
        let changed = inputs
            .as_ref()
            .is_some_and(|inputs| inputs.changed(&server, &asset_states));
        (changed || frame >= *retry_at).then_some(changed)
    };
    let admitted = accounting.plan(&mut demand.ordered, chunks, pressure, |chunk| {
        retry(chunk).is_some()
    });

    let budget = budget.as_deref().copied().unwrap_or_default();
    let mut activation_budget = budget
        .max_activations_per_frame
        .unwrap_or(grid.max_activations_per_frame);
    for &(scene, _) in &demand.ordered {
        if activation_budget == 0 || preloads == 0 {
            break;
        }
        if let Some(chunk) = chunks.get_mut(&scene)
            && let ChunkPhase::Preloading(preload) = chunk.phase
            && manager.preload_progress(preload) == Some(&SceneLoadProgress::Ready)
        {
            activation_budget -= 1;
            accounting.dirty = true;
            preloads -= 1;
            if let Ok(instance) = manager.add_partition_scene(preload, scene) {
                chunk.phase = ChunkPhase::Activating(instance);
            } else {
                chunk.back_off(frame, manager.take_failed_preload_inputs(preload));
            }
        }
    }
    let limit = budget
        .max_concurrent_preloads
        .unwrap_or(grid.max_concurrent_preloads);
    let speculative_limit = match pressure {
        MemoryPressureLevel::Nominal => limit,
        MemoryPressureLevel::Elevated => limit.div_ceil(2),
        MemoryPressureLevel::Critical => 0,
    };
    let mut preload_budget = limit.saturating_sub(preloads);
    for &(scene, request) in &demand.ordered {
        if preload_budget == 0
            || (request.speculative() && limit - preload_budget >= speculative_limit)
        {
            break;
        }
        if admitted.as_ref().is_some_and(|set| !set.contains(&scene)) {
            continue;
        }
        match chunks.entry(scene) {
            Entry::Vacant(entry) => {
                preload_budget -= 1;
                demand.residency_changed = true;
                entry.insert(Chunk {
                    phase: ChunkPhase::Preloading(manager.preload_scene(scene.scene)),
                    failures: 0,
                });
            }
            Entry::Occupied(mut entry) => {
                if let Some(changed) = retry(entry.get()) {
                    accounting.dirty = true;
                    preload_budget -= 1;
                    let chunk = entry.get_mut();
                    if changed {
                        chunk.failures = 0;
                    }
                    chunk.phase = ChunkPhase::Preloading(manager.preload_scene(scene.scene));
                }
            }
        }
    }
    accounting.dirty |= demand.residency_changed;
}
