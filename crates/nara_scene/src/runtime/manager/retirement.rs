use super::*;

pub(super) fn rollback_sync_staging(world: &mut World, instance: SceneInstanceId) {
    let Some(entry) = ({
        let mut manager = world.resource_mut::<SceneManager>();
        manager.unload.remove(&instance);
        manager.pending.remove(&instance);
        if manager.switching == Some(instance) {
            manager.switching = None;
        }
        manager.release_region(instance);
        manager.instances.remove(&instance)
    }) else {
        return;
    };
    let mut unlimited = StepBudgetTracker::unlimited();
    retire_with_budget(
        world,
        instance,
        Some(RetirementJob::new(entry, true)),
        &mut unlimited,
        false,
    );
}

pub(super) fn rollback_staging(
    world: &mut World,
    instance: SceneInstanceId,
    retain_on_failure: bool,
) {
    let Some(entry) = ({
        let mut manager = world.resource_mut::<SceneManager>();
        if !retain_on_failure {
            manager.unload.remove(&instance);
            manager.pending.remove(&instance);
            if manager.switching == Some(instance) {
                manager.switching = None;
            }
        }
        manager.release_region(instance);
        manager.instances.remove(&instance)
    }) else {
        return;
    };
    let retained = retain_on_failure
        .then(|| Instance::loading_region(entry.scene_id, entry.region, entry.generation));
    let mut unlimited = StepBudgetTracker::unlimited();
    retire_with_budget(
        world,
        instance,
        Some(RetirementJob::new(entry, false)),
        &mut unlimited,
        false,
    );
    if let Some(entry) = retained {
        world
            .resource_mut::<SceneManager>()
            .instances
            .insert(instance, entry);
    }
}

pub(super) fn unload(world: &mut World, instance: SceneInstanceId) {
    let mut unlimited = StepBudgetTracker::unlimited();
    retire_with_budget(world, instance, None, &mut unlimited, false);
}

#[cfg(test)]
pub(super) fn retire(world: &mut World, instance: SceneInstanceId, initial: Option<RetirementJob>) {
    let mut unlimited = StepBudgetTracker::unlimited();
    retire_with_budget(world, instance, initial, &mut unlimited, false);
}

pub(super) fn retire_with_budget(
    world: &mut World,
    instance: SceneInstanceId,
    mut initial: Option<RetirementJob>,
    budget: &mut StepBudgetTracker,
    respect_retire_gate: bool,
) {
    let mut pending = vec![instance];
    let mut newly_retiring = Retirement::default();
    while let Some(instance) = pending.pop() {
        let mut job = if let Some(job) = initial.take() {
            job
        } else {
            let (entry, pending_req, was_staged) = {
                let mut manager = world.resource_mut::<SceneManager>();
                manager.release_region(instance);
                let Some(entry) = manager.instances.remove(&instance) else {
                    continue;
                };
                manager.unload.remove(&instance);
                let pending_req = manager.pending.remove(&instance);
                if entry.state == SceneLoadState::Ready {
                    manager.world_revision = manager.world_revision.saturating_add(1);
                }
                if manager.main == Some(instance) {
                    manager.main = None;
                }
                if manager.switching == Some(instance) {
                    manager.switching = None;
                }
                // Failed requests can retain a placeholder while rollback still owns the members.
                if manager.unfinished_retirements.contains_key(&instance) {
                    continue;
                }
                let was_staged = entry.staged_in_world
                    || entry.state == SceneLoadState::Ready
                    || !entry.entities.is_empty();
                (entry, pending_req, was_staged)
            };

            // Cancelling an unpublished request during Loading*/Preparing/PendingPublish or Failed
            // drops the off-world state with 0 entities spawned, 0 observers, and 0 Unloaded event.
            if !was_staged {
                if let Some(region) = entry.region {
                    let key = SceneActivationKey::new(region, instance, entry.generation);
                    if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
                        gate.finish_visit(key, entry.publish_attempt);
                    }
                    if pending_req.is_some_and(|req| req.pre_publish_emitted) {
                        emit_lifecycle(
                            world,
                            SceneChunkLifecycleEvent {
                                region,
                                instance,
                                generation: entry.generation,
                                phase: SceneChunkLifecyclePhase::Cancelled,
                            },
                        );
                    }
                }
                continue;
            }
            let notify_unloaded = entry.state == SceneLoadState::Ready;
            RetirementJob::new(entry, notify_unloaded)
        };

        // On first entry into Retiring: detach from PartitionChunkLedger immediately, emit
        // SceneChunkLifecycleEvent::Retiring, and open any gated retirement barrier BEFORE
        // despawning any entities (keeping static colliders alive while nav unmounts!).
        if !job.retire_event_emitted {
            job.retire_event_emitted = true;
            if let Some(hook) = world.get_resource::<SceneRetirementHook>() {
                (hook.0)(world, instance);
            }
            if let Some(region) = job.entry.region {
                if world.contains_resource::<PartitionChunkLedger>() {
                    world.resource_scope(|world, mut ledger: Mut<PartitionChunkLedger>| {
                        ledger.on_region_retiring(world, region, instance, job.entry.generation);
                    });
                }
                if job.notify_unloaded {
                    emit_lifecycle(
                        world,
                        SceneChunkLifecycleEvent {
                            region,
                            instance,
                            generation: job.entry.generation,
                            phase: SceneChunkLifecyclePhase::Retiring,
                        },
                    );
                    if respect_retire_gate {
                        let key = SceneActivationKey::new(region, instance, job.entry.generation);
                        let gated = world
                            .get_resource_mut::<SceneActivationGate>()
                            .is_some_and(|mut gate| gate.prepare_retire(key));
                        if gated {
                            job.retire_attempt = Some(
                                world
                                    .resource::<SceneActivationGate>()
                                    .retire_attempt(key)
                                    .unwrap_or(0),
                            );
                            job.budget_or_gate_paused = true;
                            world
                                .resource_mut::<SceneManager>()
                                .unfinished_retirements
                                .insert(instance, job);
                            continue;
                        }
                    }
                }
            }
        }

        if let Some(attempt) = job.retire_attempt {
            if let Some(region) = job.entry.region {
                let key = SceneActivationKey::new(region, instance, job.entry.generation);
                let acked = world
                    .get_resource::<SceneActivationGate>()
                    .is_some_and(|gate| {
                        gate.retire_attempt(key) == Some(attempt) && gate.is_retire_acked(key)
                    });
                if !acked {
                    world
                        .resource_mut::<SceneManager>()
                        .unfinished_retirements
                        .insert(instance, job);
                    continue;
                }
                if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
                    gate.commit_retire_attempt(key, attempt);
                }
            }
            job.retire_attempt = None;
        }

        let (dependents, complete) =
            despawn_members_bounded(world, instance, &mut job, &mut newly_retiring, budget);
        pending.extend(dependents.into_iter().rev());
        let finished_notify = {
            let mut manager = world.resource_mut::<SceneManager>();
            if complete {
                manager.remove_uuid_candidates(instance, std::mem::take(&mut job.entry.entities));
            }
            if complete
                && let Some(region) = job.entry.region
                && manager.retiring_regions.get(&region) == Some(&instance)
            {
                manager.retiring_regions.remove(&region);
            }
            if !complete {
                manager.unfinished_retirements.insert(instance, job);
                None
            } else {
                Some((
                    job.entry.region,
                    job.entry.generation,
                    job.entry.scene_id,
                    job.notify_unloaded,
                ))
            }
        };
        if let Some((region, generation, scene_id, notify_unloaded)) = finished_notify {
            if let Some(region) = region
                && let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>()
            {
                gate.finish_visit(SceneActivationKey::new(region, instance, generation), None);
            }
            if notify_unloaded {
                emit(world, SceneEvent::Unloaded { instance, scene_id });
                if let Some(region) = region {
                    emit_lifecycle(
                        world,
                        SceneChunkLifecycleEvent {
                            region,
                            instance,
                            generation,
                            phase: SceneChunkLifecyclePhase::Unloaded,
                        },
                    );
                }
            }
        }
    }
    world
        .resource_mut::<SceneManager>()
        .clear_retirement(newly_retiring);
}

#[derive(Default)]
pub(super) struct Cleanup {
    slots: EntityHashMap<EntityUuid>,
    pending: BTreeSet<Entity>,
    stack: Vec<Entity>,
    scan: Vec<(Entity, usize)>,
    scanned: EntityHashSet,
    inspected: BTreeSet<(Entity, Entity)>,
    visited: EntityHashSet,
    detached: BTreeSet<(Entity, Entity)>,
    stalled: Option<(Entity, Entity)>,
    started: bool,
}

fn despawn_members_bounded(
    world: &mut World,
    instance: SceneInstanceId,
    job: &mut RetirementJob,
    newly_retiring: &mut Retirement,
    budget: &mut StepBudgetTracker,
) -> (BTreeSet<SceneInstanceId>, bool) {
    world.init_resource::<SceneMemberIndex>();
    let committed = job.entry.state == SceneLoadState::Ready;
    let plan = &mut job.cleanup;
    if !plan.started {
        plan.started = true;
        plan.slots
            .extend(job.entry.entities.iter().map(|(&uuid, &e)| (e, uuid)));
        plan.pending.extend(plan.slots.keys().copied());
        plan.pending.extend(scene_members(world, instance));
        job.total_entities = job.total_entities.max(plan.pending.len());
        if committed {
            plan.scan.extend(
                plan.pending
                    .iter()
                    .copied()
                    .filter(|&e| world.get::<Children>(e).is_some())
                    .map(|e| (e, 0)),
            );
        }
    }
    if world
        .resource_mut::<SceneManager>()
        .retiring
        .instances
        .insert(instance)
    {
        newly_retiring.instances.insert(instance);
    }
    let mut dependents = BTreeSet::new();
    let mut passes = 0;
    // Bound observer-created work even for synchronous rollback. Resume at the exact
    // edge next step. A leaf consumes one unit, a descent or detach consumes one.
    let mut fuel = plan.pending.len().saturating_mul(4).saturating_add(4096);
    if let Some(pair) = plan.stalled.take() {
        plan.detached.remove(&pair);
    }
    while fuel > 0 && budget.retire_remaining() > 0 {
        fuel -= 1;
        // Reserve cascade owners before any removal hook can detach a different root.
        if let Some((parent, slot)) = plan.scan.pop() {
            if slot == 0 && !plan.scanned.insert(parent) {
                continue;
            }
            if let Some(&child) = world.get::<Children>(parent).and_then(|c| c.get(slot)) {
                plan.scan.push((parent, slot + 1));
                plan.inspected.insert((parent, child));
                budget.consume_retire(1);
                if world.get::<PersistentWorldMember>(child).is_some()
                    || world.get::<PersistentWorldOwned>(child).is_some()
                {
                    continue;
                }
                if let Some(&SceneMember(dep)) = world.get::<SceneMember>(child)
                    && dep != instance
                {
                    if !plan.slots.contains_key(&child)
                        && world.get::<PrefabParentUnloadPolicy>(child)
                            == Some(&PrefabParentUnloadPolicy::DespawnWithParent)
                    {
                        dependents.insert(dep);
                        if world
                            .resource_mut::<SceneManager>()
                            .retiring
                            .instances
                            .insert(dep)
                        {
                            newly_retiring.instances.insert(dep);
                        }
                    }
                } else if !plan.pending.contains(&child) && world.get::<Children>(child).is_some() {
                    plan.scan.push((child, 0));
                }
            }
            continue;
        }
        if plan.stack.is_empty() {
            if plan.pending.is_empty() {
                world.flush();
                plan.pending.extend(scene_members(world, instance));
                passes += 1;
                if passes >= 8 {
                    break;
                }
            }
            let Some(&root) = plan.pending.first() else {
                break;
            };
            plan.visited.insert(root);
            plan.stack.push(root);
        }
        let entity = plan.stack[plan.stack.len() - 1];
        let owned = |e| {
            let owner = world.get::<SceneMember>(e).map(|m| m.0);
            let slot = plan.slots.contains_key(&e);
            if slot && !committed {
                return true;
            }
            if world.get::<PersistentWorldMember>(e).is_some()
                || world.get::<PersistentWorldOwned>(e).is_some()
            {
                return false;
            }
            owner.is_none_or(|id| {
                id == instance
                    || (slot
                        && world.resource::<SceneManager>().state(id)
                            != Some(&SceneLoadState::Ready))
            })
        };
        let managed = plan.pending.contains(&entity)
            || ancestor_chain(world, entity)
                .skip(1)
                .take_while(|&p| owned(p))
                .any(|p| plan.pending.contains(&p));
        if managed && owned(entity) && world.get_entity(entity).is_ok() {
            if let Some(&child) = world
                .get::<Children>(entity)
                .and_then(|children| children.last())
            {
                if owned(child) {
                    if !plan.inspected.remove(&(entity, child)) {
                        budget.consume_retire(1);
                    }
                    if !plan.visited.insert(child) {
                        plan.stalled = Some((entity, child));
                        break;
                    }
                    plan.stack.push(child);
                } else {
                    budget.consume_retire(1);
                    if !plan.detached.insert((entity, child)) {
                        plan.stalled = Some((entity, child));
                        break;
                    }
                    if committed
                        && !plan.slots.contains_key(&child)
                        && world.get::<PrefabParentUnloadPolicy>(child)
                            == Some(&PrefabParentUnloadPolicy::DespawnWithParent)
                        && let Some(&SceneMember(dep)) = world.get::<SceneMember>(child)
                        && dep != instance
                    {
                        dependents.insert(dep);
                        let mut manager = world.resource_mut::<SceneManager>();
                        if manager.retiring.instances.insert(dep) {
                            newly_retiring.instances.insert(dep);
                        }
                        if manager.retiring.entities.insert(child) {
                            newly_retiring.entities.insert(child);
                        }
                    }
                    if let Ok(mut target) = world.get_entity_mut(child) {
                        target.remove::<ChildOf>();
                    }
                    world.flush();
                }
                continue;
            }
            if world
                .resource_mut::<SceneManager>()
                .retiring
                .entities
                .insert(entity)
            {
                newly_retiring.entities.insert(entity);
            }
            world.despawn(entity);
        }
        budget.consume_retire(1);
        plan.stack.pop();
        plan.visited.remove(&entity);
        plan.pending.remove(&entity);
        if let Some(uuid) = plan.slots.remove(&entity) {
            job.entry.entities.remove(&uuid);
            world
                .resource_mut::<SceneManager>()
                .remove_uuid_candidates(instance, [(uuid, entity)]);
        }
    }
    world.flush();
    let remaining = plan.pending.len().max(
        world
            .resource::<SceneMemberIndex>()
            .0
            .get(&instance)
            .map_or(0, |members| members.len()),
    );
    let complete = remaining == 0 && plan.stack.is_empty();
    job.budget_or_gate_paused = !complete && (passes < 8 || plan.stalled.is_some());
    job.state = SceneLoadState::Retiring {
        remaining,
        total: job.total_entities.max(remaining),
    };
    (dependents, complete)
}

impl SceneManager {
    /// The parent and child that prevented safe cleanup on the latest retirement step.
    pub fn retirement_stall(&self, instance: SceneInstanceId) -> Option<(Entity, Entity)> {
        self.unfinished_retirements.get(&instance)?.cleanup.stalled
    }
    fn clear_retirement(&mut self, retirement: Retirement) {
        for entity in retirement.entities {
            self.retiring.entities.remove(&entity);
        }
        for instance in retirement.instances {
            self.retiring.instances.remove(&instance);
        }
    }
}

pub(super) fn scene_members(
    world: &World,
    instance: SceneInstanceId,
) -> impl Iterator<Item = Entity> + '_ {
    world
        .resource::<SceneMemberIndex>()
        .0
        .get(&instance)
        .into_iter()
        .flatten()
        .copied()
}

pub(super) fn ancestor_chain(world: &World, entity: Entity) -> impl Iterator<Item = Entity> + '_ {
    let mut visited = EntityHashSet::default();
    std::iter::successors(Some(entity), |&entity| {
        world.get::<ChildOf>(entity).map(ChildOf::parent)
    })
    .take_while(move |&entity| visited.insert(entity))
}
