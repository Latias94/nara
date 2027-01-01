//! Optional `scene-runtime` partition lifecycle bridges for 2D grid navigation and 3D tiled
//! navigation meshes.
//!
//! Subscribes to [`nara_scene::SceneChunkLifecycleEvent`] and participates in
//! [`nara_scene::SceneActivationGate`] during `CoreStage::TaskUpdate` (working identically under
//! display `App::update` and deterministic `App::step_fixed`):
//! - Mounts navigation tiles/chunks on `PrePublish` and acknowledges readiness before `Ready`.
//! - Releases pre-mounted tiles/chunks cleanly if activation is `Cancelled` or `Failed`.
//! - Unmounts tiles/chunks on `Retiring` strictly BEFORE static colliders despawn, verifying
//!   current `(instance, generation)` ownership so stale retirements never evict a newer visit at
//!   the same [`nara_scene::RegionId`].

use std::collections::{BTreeMap, BTreeSet};

use nara_app::{
    App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RollbackCompatibility,
};
use nara_ecs::{IntoScheduleConfigs, MessageCursor, Messages, Mut, Resource, World};
use nara_scene::{
    RegionId, SCENE_PLUGIN_ID, SceneActivationGate, SceneActivationKey, SceneChunkLifecycleEvent,
    SceneInstanceId, SceneUpdateSet, spatial::SpatialTaskSet,
};

#[cfg(feature = "2d")]
use crate::{GridNav2d, NavChunkCoord2d, PartitionedGridNav2d};
#[cfg(feature = "3d")]
use crate::{NavMeshTile3d, NavTileCoord, TiledNavMesh3d};

use crate::runtime::Retirement;
use nara_scene::SceneChunkLifecyclePhase as Phase;
type Key = SceneActivationKey;
type Event = SceneChunkLifecycleEvent;
fn key(e: &Event) -> Key {
    Key::new(e.region, e.instance, e.generation)
}

#[derive(Default)]
struct Ledger<C> {
    regions: BTreeMap<RegionId, (Key, BTreeSet<C>)>,
    coords: BTreeMap<C, Key>,
}
impl<C: Copy + Ord> Ledger<C> {
    fn remove(&mut self, coord: C) {
        if let Some(old) = self.coords.remove(&coord) {
            let (_, coords) = self.regions.get_mut(&old.region).expect("paired ownership");
            coords.remove(&coord);
            if coords.is_empty() {
                self.regions.remove(&old.region);
            }
        }
    }
    fn publish(&mut self, key: Key, coords: BTreeSet<C>) -> usize {
        let mut removed = 0;
        if let Some((_, old)) = self.regions.remove(&key.region) {
            for c in old {
                self.coords.remove(&c);
                removed += usize::from(!coords.contains(&c));
            }
        }
        if !coords.is_empty() {
            for &c in &coords {
                self.remove(c);
                self.coords.insert(c, key);
            }
            self.regions.insert(key.region, (key, coords));
        }
        removed
    }
}

#[derive(Default)]
struct Activations<C> {
    // Only committed visits own an ID. A retired ID must never alias a live region.
    latest: BTreeMap<RegionId, (Key, u64)>,
    last_region: u64,
    // Keep terminal visits through the next reader batch for delayed PrePublish.
    cancelled: BTreeMap<Key, bool>,
    waiting: Vec<(Event, bool)>,
    cursor: MessageCursor<Event>,
    ledger: Ledger<C>,
    pending: Option<(Key, Option<u64>, BTreeSet<C>)>,
    mounted: u64,
    unmounted: u64,
    stale_retire_ignored: u64,
    released_on_abort: u64,
}
impl<C: Copy + Ord> Activations<C> {
    fn cancel(&mut self, k: Key) {
        self.cancelled.insert(k, true);
    }
    fn owner(&self, key: Key) -> hodox::TileOwner {
        let region = self.latest.get(&key.region).map_or_else(
            || {
                self.last_region
                    .checked_add(1)
                    .expect("exhausted region IDs")
            },
            |&(_, id)| id,
        );
        hodox::TileOwner {
            region,
            instance: key.instance.raw(),
            generation: key.generation,
        }
    }
    fn retire_visit(&mut self, k: Key) {
        if self
            .latest
            .get(&k.region)
            .is_some_and(|&(active, _)| active == k)
        {
            self.latest.remove(&k.region);
        }
    }
}

// A missing barrier is only an immediate publication for an independent event.
// A gate may already have been cancelled by the manager before this reader runs.
enum Decision {
    Ignore,
    Prepare,
    Immediate,
}
fn decision(world: &World, k: Key, was_gated: bool) -> Decision {
    let gate = world.resource::<SceneActivationGate>();
    if gate.is_aborted(k) {
        return Decision::Ignore;
    }
    if gate.is_publish_pending(k) {
        return Decision::Prepare;
    }
    if was_gated {
        return Decision::Ignore;
    }
    Decision::Immediate
}

trait Bridge: Resource<Mutability = nara_ecs::bevy_ecs::component::Mutable> + Sized {
    type Coord: Copy + Ord;
    const PARTICIPANT: &'static str;
    fn flow(&mut self) -> &mut Activations<Self::Coord>;
    fn begin_tick(&mut self, world: &mut World, tick: u64);
    fn prepare(
        &mut self,
        world: &mut World,
        k: Key,
        owner: hodox::TileOwner,
        old: Vec<(Self::Coord, hodox::TileOwner)>,
    ) -> Result<BTreeSet<Self::Coord>, String>;
    fn decide(&mut self, world: &mut World, accept: bool) -> bool;
    fn retire(&mut self, world: &mut World, c: Self::Coord, owner: hodox::TileOwner) -> Retirement;

    fn finish(&mut self, world: &mut World, k: Key, accept: bool) -> bool {
        if self.flow().pending.as_ref().is_none_or(|(p, _, _)| *p != k) {
            return true;
        }
        if !self.decide(world, accept) {
            return false;
        }
        let flow = self.flow();
        let (_, _, coords) = flow.pending.take().expect("resolved activation");
        if accept {
            let id = flow.owner(k).region;
            flow.last_region = flow.last_region.max(id);
            flow.latest.insert(k.region, (k, id));
            flow.mounted += coords.len() as u64;
            flow.unmounted += flow.ledger.publish(k, coords) as u64;
        } else {
            flow.released_on_abort += coords.len() as u64;
        }
        true
    }
    fn release(&mut self, world: &mut World, k: Key, abort: bool) -> bool {
        let Some((_, coords)) = self
            .flow()
            .ledger
            .regions
            .get(&k.region)
            .filter(|(owner, _)| *owner == k)
        else {
            self.flow().retire_visit(k);
            if !abort {
                self.flow().stale_retire_ignored += 1;
            }
            return true;
        };
        let coords = coords.clone();
        let owner = self.flow().owner(k);
        for c in coords {
            match self.retire(world, c, owner) {
                Retirement::Failed => return false,
                Retirement::StaleOwner => self.flow().stale_retire_ignored += 1,
                Retirement::Retired if abort => self.flow().released_on_abort += 1,
                Retirement::Retired => self.flow().unmounted += 1,
            }
            self.flow().ledger.remove(c);
        }
        self.flow().retire_visit(k);
        true
    }
    fn drive(&mut self, world: &mut World) {
        let Some(messages) = world.get_resource::<Messages<Event>>() else {
            return;
        };
        let flow = self.flow();
        flow.cancelled.retain(|_, fresh| std::mem::take(fresh));
        let mut events = std::mem::take(&mut flow.waiting);
        events.extend(flow.cursor.read(messages).map(|&e| (e, false)));
        let cancellations = world
            .resource_mut::<SceneActivationGate>()
            .take_cancelled_publish_attempts(Self::PARTICIPANT);
        let gate = world.resource::<SceneActivationGate>();
        let mut retries = BTreeSet::new();
        for (k, attempt) in cancellations {
            if gate
                .publish_attempt(k)
                .is_some_and(|current| current > attempt)
            {
                retries.insert(k);
            } else {
                flow.cancel(k);
            }
        }
        for &k in &retries {
            // Replace stale queued work and ensure a new ACK even without another event.
            events.retain(|(event, _)| {
                key(event) != k || matches!(event.phase, Phase::Retiring | Phase::Unloaded)
            });
            events.push((
                Event {
                    region: k.region,
                    instance: k.instance,
                    generation: k.generation,
                    phase: Phase::PrePublish,
                },
                true,
            ));
            flow.cancelled.remove(&k);
        }
        if events.is_empty() && flow.pending.is_none() {
            return;
        }
        let terminal = events
            .iter()
            .filter(|(e, _)| {
                matches!(
                    e.phase,
                    Phase::Cancelled | Phase::Failed | Phase::Unloaded | Phase::Retiring
                )
            })
            .map(|(e, _)| key(e))
            .collect::<BTreeSet<_>>();
        for &k in &terminal {
            flow.cancel(k);
            let mut gate = world.resource_mut::<SceneActivationGate>();
            if gate.is_publish_pending(k) {
                gate.abort(k);
            }
        }
        let _fp = hodox::verim::fp_guard::DeterministicFpGuard::enter();
        if let Some(tick) = world
            .get_resource::<nara_app::FixedTime>()
            .map(|t| t.tick())
        {
            self.begin_tick(world, tick);
        }
        if let Some(&(k, attempt, _)) = self.flow().pending.as_ref() {
            let gate = world.resource::<SceneActivationGate>();
            let ready = events
                .iter()
                .any(|(e, _)| key(e) == k && e.phase == Phase::Ready);
            // Keep recognizing the old stage if releasing it had to be retried on another tick.
            let superseded = gate
                .publish_attempt(k)
                .is_some_and(|active| Some(active) != attempt);
            if superseded
                || terminal.contains(&k)
                || gate.is_aborted(k)
                || (!gate.is_publish_pending(k) && !ready)
            {
                if !superseded {
                    self.flow().cancel(k);
                }
                if !self.finish(world, k, false) {
                    self.flow().waiting = events;
                    return;
                }
            }
        }
        for (event, gated) in events {
            let k = key(&event);
            match event.phase {
                Phase::PrePublish => {
                    if self
                        .flow()
                        .pending
                        .as_ref()
                        .is_some_and(|(p, _, _)| *p == k)
                    {
                        continue;
                    }
                    let mode = decision(world, k, gated);
                    if matches!(mode, Decision::Ignore) {
                        self.flow().cancel(k);
                        continue;
                    }
                    let flow = self.flow();
                    // A cancellation drained on an earlier tick only rules out late,
                    // ungated events. A new live barrier owns its own acknowledgement.
                    let attempt = world.resource::<SceneActivationGate>().publish_attempt(k);
                    if attempt.is_some() {
                        flow.cancelled.remove(&k);
                    }
                    if flow.cancelled.contains_key(&k)
                        || flow
                            .latest
                            .get(&k.region)
                            .is_some_and(|(active, _)| active.generation >= k.generation)
                    {
                        if matches!(mode, Decision::Prepare) {
                            let mut gate = world.resource_mut::<SceneActivationGate>();
                            if let Some(attempt) = attempt {
                                gate.abort_attempt(k, attempt);
                            } else {
                                gate.abort(k);
                            }
                        }
                        continue;
                    }
                    if flow.pending.is_some() {
                        flow.waiting
                            .push((event, matches!(mode, Decision::Prepare)));
                        continue;
                    }
                    let owner = flow.owner(k);
                    let mut old = Vec::new();
                    if let Some((prior, coords)) = flow.ledger.regions.get(&k.region).cloned() {
                        let old_owner = flow.owner(prior);
                        old.extend(coords.into_iter().map(|c| (c, old_owner)));
                    }
                    match self.prepare(world, k, owner, old) {
                        Ok(coords) => {
                            self.flow().pending = Some((k, attempt, coords));
                            if matches!(mode, Decision::Prepare) {
                                let mut gate = world.resource_mut::<SceneActivationGate>();
                                if let Some(attempt) = attempt {
                                    gate.ack_publish_attempt(k, attempt, Self::PARTICIPANT);
                                } else {
                                    gate.ack_publish(k, Self::PARTICIPANT);
                                }
                            } else if !self.finish(world, k, true) {
                                self.flow().waiting.push((
                                    Event {
                                        phase: Phase::Ready,
                                        ..event
                                    },
                                    false,
                                ));
                            }
                        }
                        Err(_) => {
                            let mut gate = world.resource_mut::<SceneActivationGate>();
                            if let Some(attempt) = attempt {
                                gate.abort_attempt(k, attempt);
                            } else {
                                gate.abort(k);
                            }
                        }
                    }
                }
                Phase::Ready => {
                    if !terminal.contains(&k)
                        && !world.resource::<SceneActivationGate>().is_aborted(k)
                        && !self.finish(world, k, true)
                    {
                        self.flow().waiting.push((event, false));
                    }
                }
                Phase::Cancelled | Phase::Failed | Phase::Retiring | Phase::Unloaded => {
                    let retiring = event.phase == Phase::Retiring;
                    if self.flow().pending.is_some() || !self.release(world, k, !retiring) {
                        self.flow().waiting.push((event, false));
                    } else if retiring {
                        world
                            .resource_mut::<SceneActivationGate>()
                            .ack_retire(k, Self::PARTICIPANT);
                    }
                }
            }
        }
    }
}
fn drive<B: Bridge>(world: &mut World) {
    if world.contains_resource::<B>() {
        world.resource_scope(|world, mut state: Mut<B>| state.drive(world));
    }
}

#[cfg(feature = "2d")]
mod bridge2d;
#[cfg(feature = "2d")]
pub use bridge2d::*;
#[cfg(feature = "3d")]
mod bridge3d;
#[cfg(feature = "3d")]
pub use bridge3d::*;

#[cfg(all(test, feature = "2d"))]
mod tests {
    use super::*;

    #[test]
    fn retired_and_cancelled_visits_expire_without_reusing_owner_ids() {
        let mut world = World::new();
        world.init_resource::<SceneActivationGate>();
        world.init_resource::<Messages<Event>>();
        world.init_resource::<PartitionNav2dProvider>();
        world.insert_resource(PartitionedGridNav2d::new(2, 2, 1., glam::Vec2::ZERO).unwrap());
        let mut state = PartitionNav2dBridgeState::default();
        let scene = "0193fb00-1111-7000-8000-000000000011".parse().unwrap();
        let event = |x, phase| Event {
            region: RegionId::new(scene, [x, 0, 0]),
            instance: SceneInstanceId::from_raw(1),
            generation: 1,
            phase,
        };
        let mut send = |state: &mut PartitionNav2dBridgeState, e| {
            let mut messages = world.resource_mut::<Messages<Event>>();
            messages.update();
            messages.write(e);
            state.drive(&mut world);
        };
        for x in 0..64 {
            send(&mut state, event(x, Phase::PrePublish));
            if x == 2 {
                assert_ne!(
                    state.flow().owner(key(&event(1, Phase::Ready))).region,
                    state.flow().owner(key(&event(2, Phase::Ready))).region
                );
            }
            if x != 1 {
                send(&mut state, event(x, Phase::Retiring));
            }
            send(&mut state, event(x + 100, Phase::Cancelled));
            send(&mut state, event(x + 100, Phase::PrePublish));
            assert!(state.flow().latest.len() <= 1);
            assert!(state.flow().cancelled.len() <= 2);
        }
        send(&mut state, event(1, Phase::Retiring));
        state.drive(&mut world);
        state.drive(&mut world);
        let flow = state.flow();
        assert!(flow.latest.is_empty() && flow.cancelled.is_empty());
        assert!(flow.ledger.coords.is_empty() && flow.ledger.regions.is_empty());
        assert_eq!((flow.mounted, flow.unmounted), (64, 64));
    }
}
