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
                        gate.cancel_publish(key);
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
                            job.awaiting_retire_ack = true;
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

        if job.awaiting_retire_ack {
            if let Some(region) = job.entry.region {
                let key = SceneActivationKey::new(region, instance, job.entry.generation);
                let acked = world
                    .get_resource::<SceneActivationGate>()
                    .is_none_or(|gate| gate.is_retire_acked(key));
                if !acked {
                    world
                        .resource_mut::<SceneManager>()
                        .unfinished_retirements
                        .insert(instance, job);
                    continue;
                }
                if let Some(mut gate) = world.get_resource_mut::<SceneActivationGate>() {
                    gate.commit_retire(key);
                }
            }
            job.awaiting_retire_ack = false;
        }

        let (dependents, complete) = if budget.is_unlimited() {
            despawn_members(world, instance, &mut job, &mut newly_retiring)
        } else {
            despawn_members_bounded(world, instance, &mut job, &mut newly_retiring, budget)
        };
        pending.extend(dependents.into_iter().rev());
        let retired_candidates: Vec<_> = if complete {
            job.entry
                .entities
                .iter()
                .map(|(&uuid, &live)| (uuid, live))
                .collect()
        } else {
            job.entry
                .entities
                .iter()
                .filter(|&(&uuid, &live)| {
                    !has_live_identity(
                        world,
                        LiveEntityAddress {
                            instance,
                            entity: uuid,
                        },
                        live,
                    )
                })
                .map(|(&uuid, &live)| (uuid, live))
                .collect()
        };
        let finished_notify = {
            let mut manager = world.resource_mut::<SceneManager>();
            manager.remove_uuid_candidates(instance, retired_candidates);
            if complete
                && let Some(region) = job.entry.region
                && manager.retiring_regions.get(&region) == Some(&instance)
            {
                manager.retiring_regions.remove(&region);
            }
            if !complete {
                manager.unfinished_retirements.insert(instance, job);
                None
            } else if job.notify_unloaded {
                Some((job.entry.region, job.entry.generation, job.entry.scene_id))
            } else {
                None
            }
        };
        if let Some((region, generation, scene_id)) = finished_notify {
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
    world
        .resource_mut::<SceneManager>()
        .clear_retirement(newly_retiring);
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
    let transferred = |world: &World, entity| {
        committed
            && (world.get::<PersistentWorldMember>(entity).is_some()
                || world.get::<PersistentWorldOwned>(entity).is_some()
                || world
                    .get::<SceneMember>(entity)
                    .is_some_and(|&SceneMember(owner)| {
                        owner != instance
                            && world.resource::<SceneManager>().state(owner)
                                == Some(&SceneLoadState::Ready)
                    }))
    };

    const MAX_CLEANUP_PASSES: usize = 8;
    let mut dependents = BTreeSet::new();
    let mut hit_budget = false;

    for _ in 0..MAX_CLEANUP_PASSES {
        if job.queue.is_empty() {
            job.owned_set.clear();
            job.transferred_slots.clear();
            for &entity in job.entry.entities.values() {
                if transferred(world, entity) {
                    job.transferred_slots.insert(entity);
                } else if world.get_entity(entity).is_ok() {
                    job.owned_set.insert(entity);
                }
            }
            for entity in scene_members(world, instance) {
                if world.get_entity(entity).is_ok() {
                    job.owned_set.insert(entity);
                }
            }
            if job.owned_set.is_empty() {
                job.budget_or_gate_paused = false;
                job.state = SceneLoadState::Retiring {
                    remaining: 0,
                    total: job.total_entities,
                };
                return (dependents, true);
            }
            let (despawn, detach) = retirement_order(
                world,
                instance,
                &job.owned_set,
                &job.transferred_slots,
                committed,
            );
            dependents.extend(detach.iter().filter_map(|&(_, dep)| dep));
            {
                let mut manager = world.resource_mut::<SceneManager>();
                newly_retiring.instances.extend(
                    std::iter::once(instance)
                        .chain(dependents.iter().copied())
                        .filter(|&inst| manager.retiring.instances.insert(inst)),
                );
                newly_retiring.entities.extend(
                    despawn
                        .iter()
                        .copied()
                        .chain(
                            detach
                                .iter()
                                .filter_map(|(entity, dep)| dep.map(|_| *entity)),
                        )
                        .filter(|&entity| manager.retiring.entities.insert(entity)),
                );
            }
            for (entity, _) in detach {
                if let Ok(mut target) = world.get_entity_mut(entity) {
                    target.remove::<ChildOf>();
                }
            }
            job.total_entities = job.total_entities.max(despawn.len());
            // Reverse so popping from the end despawns children (leaves) first in O(1)!
            let mut stack = despawn;
            stack.reverse();
            job.queue = stack;
        }

        let limit = budget.retire_remaining();
        if limit == 0 {
            hit_budget = true;
            break;
        }
        let mut despawned_this_pass = 0usize;
        let under_retiring_owner = |world: &World, owned: &BTreeSet<Entity>, entity| {
            ancestor_chain(world, entity)
                .skip(1)
                .take_while(|parent| {
                    (owned.contains(parent) || world.get::<SceneMember>(*parent).is_none())
                        && world.get::<PersistentWorldMember>(*parent).is_none()
                        && world.get::<PersistentWorldOwned>(*parent).is_none()
                })
                .find(|parent| owned.contains(parent))
                .is_some_and(|parent| !transferred(world, parent))
        };

        while despawned_this_pass < limit {
            if despawned_this_pass > 0 && budget.time_exceeded() {
                hit_budget = true;
                break;
            }
            let Some(entity) = job.queue.pop() else {
                break;
            };
            if transferred(world, entity) {
                if under_retiring_owner(world, &job.owned_set, entity)
                    && let Ok(mut target) = world.get_entity_mut(entity)
                {
                    target.remove::<ChildOf>();
                }
                continue;
            }
            if (job.owned_set.contains(&entity)
                || under_retiring_owner(world, &job.owned_set, entity))
                && world.get_entity(entity).is_ok()
            {
                loop {
                    let mut foreign = Vec::new();
                    let mut visited = EntityHashSet::default();
                    let mut stack = vec![entity];
                    while let Some(node) = stack.pop() {
                        if !visited.insert(node) {
                            continue;
                        }
                        let Some(children) = world.get::<Children>(node) else {
                            continue;
                        };
                        for &child in children.iter() {
                            if (world.get::<PersistentWorldMember>(child).is_some()
                                || world.get::<PersistentWorldOwned>(child).is_some())
                                && (!job.owned_set.contains(&child) || transferred(world, child))
                            {
                                foreign.push((child, None));
                            } else if let Some(&SceneMember(owner)) =
                                world.get::<SceneMember>(child)
                                && owner != instance
                                && (!job.owned_set.contains(&child) || transferred(world, child))
                            {
                                let dependent = (committed
                                    && !job.transferred_slots.contains(&child)
                                    && !transferred(world, child)
                                    && world.get::<PrefabParentUnloadPolicy>(child)
                                        == Some(&PrefabParentUnloadPolicy::DespawnWithParent))
                                .then_some(owner);
                                foreign.push((child, dependent));
                            } else {
                                stack.push(child);
                            }
                        }
                    }
                    if foreign.is_empty() {
                        break;
                    }
                    for &(child, dependent) in &foreign {
                        if let Some(dependent) = dependent {
                            dependents.insert(dependent);
                        }
                        if let Ok(mut target) = world.get_entity_mut(child) {
                            target.remove::<ChildOf>();
                        }
                    }
                }
                if !transferred(world, entity)
                    && (job.owned_set.contains(&entity)
                        || under_retiring_owner(world, &job.owned_set, entity))
                    && let Ok(entity_mut) = world.get_entity_mut(entity)
                {
                    entity_mut.despawn();
                    despawned_this_pass += 1;
                    budget.consume_retire(1);
                }
            }
        }
        world.flush();
        if !job.queue.is_empty() {
            hit_budget = true;
            break;
        }
    }

    let remaining_members = scene_members(world, instance).count();
    let complete = job.queue.is_empty() && remaining_members == 0;
    let remaining = job.queue.len().max(remaining_members);
    job.budget_or_gate_paused = !complete && hit_budget;
    job.state = SceneLoadState::Retiring {
        remaining,
        total: job.total_entities.max(remaining),
    };
    (dependents, complete)
}

impl SceneManager {
    fn clear_retirement(&mut self, retirement: Retirement) {
        for entity in retirement.entities {
            self.retiring.entities.remove(&entity);
        }
        for instance in retirement.instances {
            self.retiring.instances.remove(&instance);
        }
    }
}

fn despawn_members(
    world: &mut World,
    instance: SceneInstanceId,
    job: &mut RetirementJob,
    newly_retiring: &mut Retirement,
) -> (BTreeSet<SceneInstanceId>, bool) {
    despawn_members_bounded(
        world,
        instance,
        job,
        newly_retiring,
        &mut StepBudgetTracker::unlimited(),
    )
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

type DetachedInstances = Vec<(Entity, Option<SceneInstanceId>)>;

fn retirement_order(
    world: &World,
    instance: SceneInstanceId,
    entities: &BTreeSet<Entity>,
    transferred: &EntityHashSet,
    committed: bool,
) -> (Vec<Entity>, DetachedInstances) {
    let mut visited = EntityHashSet::default();
    let mut despawn = Vec::new();
    let mut detach = Vec::new();
    let mut pending: Vec<_> = entities
        .iter()
        .rev()
        .map(|&entity| (entity, false))
        .collect();
    while let Some((entity, returning)) = pending.pop() {
        if returning {
            despawn.push(entity);
            continue;
        }
        if !visited.insert(entity) {
            continue;
        }
        if !entities.contains(&entity)
            && (world.get::<PersistentWorldMember>(entity).is_some()
                || world.get::<PersistentWorldOwned>(entity).is_some())
        {
            detach.push((entity, None));
        } else if !entities.contains(&entity)
            && let Some(&SceneMember(child)) = world.get::<SceneMember>(entity)
            && child != instance
        {
            let dependent = (committed
                && !transferred.contains(&entity)
                && world.get::<PrefabParentUnloadPolicy>(entity)
                    == Some(&PrefabParentUnloadPolicy::DespawnWithParent))
            .then_some(child);
            detach.push((entity, dependent));
        } else {
            // Remove children first so Bevy's linked despawns cannot recurse down the hierarchy.
            pending.push((entity, true));
            if let Some(children) = world.get::<Children>(entity) {
                pending.extend(children.iter().rev().map(|&child| (child, false)));
            }
        }
    }
    (despawn, detach)
}
