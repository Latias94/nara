use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::{BTreeMap, BinaryHeap, HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use nara_app::SimClock;
use nara_asset::{AssetSlotRevision, Assets, Handle};
use nara_ecs::{Component, DetectChangesMut, Entity, Local, QueryState, With, World};
use nara_reflect::Schema;

use super::{
    AnimNotifyStateEvent, AnimNotifyStateWindow, AnimParam, AnimationEvent, AnimationGraph,
    AnimationGraphError, AnimationPlayId, AnimationStateEvent, AnimationStateEventKind,
    AnimationUpdateCadence, RootMotion3d, RootMotionDelta, SyncGroupBinding, TransitionBlendMode,
    definition::{MAX_NAME_BYTES, MAX_NODES, Machine, State},
    loader::{GraphClipHandle, RuntimeNode as Node},
    pose::{Bindings, Motion, MotionScratch, Pose, PoseScratch, Sample},
    root_motion::{RootMotionContext, preserve_owner_plane},
};
use crate::{
    AnimationIds, ClockDeltas, KeyframeValue, PropertyAnimationClip, PropertyAnimationClipError,
    PropertyAnimationError, PropertyMarker,
    clip::validate_markers,
    player::{
        CommitProperty, PropertySample, commit_properties, read_rest_property, scene_target,
        stage_properties,
    },
};
use nara_scene::spatial::Transform;

mod assets;
mod checkpoint;
mod controls;
mod evaluate;
mod inertialize;
mod reload;
#[cfg(test)]
#[path = "../../tests/unit/animation/graph/playback/tests.rs"]
mod tests;
mod tick;
#[cfg(feature = "authoring")]
pub(super) use tick::preview_tick;

use assets::{Candidate, request_clips, resolve_graph};
use evaluate::{Evaluation, Influence};
use inertialize::GraphInertializer;
use reload::{DeadBlend, Snapshot};
pub(crate) use tick::advance;

const STATE_EVENTS_PER_TICK: usize = 1024;
const NOTIFY_EVENTS_PER_TICK: usize = 2048;
const NOTIFY_SCANS_PER_TICK: usize = 65536;

/// Advances an independent instance of a shared animation graph.
/// On the same entity, this player owns sampling while a property player is suspended.
#[derive(Component, Clone)]
#[component(on_discard = discard_player)]
pub struct AnimationGraphPlayer {
    presentation: GraphPresentation,
    graph: Handle<AnimationGraph>,
    pub clock: SimClock,
    parameters: BTreeMap<String, AnimParam>,
    navigation: BTreeMap<Vec<String>, StateRequest>,
    next_request: u64,
    marker_threshold: f32,
    marker_overlays: HashMap<Handle<PropertyAnimationClip>, Vec<PropertyMarker>>,
    notify_config_rev: u64,
    notify_windows: NotifyWindows,
    active_notify_windows: BTreeMap<NotifyWindowKey, ActiveNotifyWindow>,
    sync_group_bindings: BTreeMap<Vec<String>, SyncGroupBinding>,
    sync_bindings_rev: u64,
    sync_groups: BTreeMap<String, SyncGroupState>,
    // Single cuts change which clocks advance. Spring tuning is local to the display.
    single_cut_transitions: bool,
    #[cfg(feature = "skeletal-3d")]
    skeletal_scalars: Vec<f32>,
    playing: bool,
    sampling: bool,
    runtime: Option<Playback>,
    candidate: Option<Candidate>,
    bindings: Bindings,
    held_fields: Vec<usize>,
    error: Option<AnimationGraphError>,
}

/// Camera-dependent history never participates in fixed writes or rollback.
#[derive(Clone)]
struct GraphPresentation {
    transition_halflife: f32,
    request_halflives: BTreeMap<u64, f32>,
    update_cadence: AnimationUpdateCadence,
    uro_tick: u64,
    uro_skipped_pose_evals: u64,
    uro_accumulated_delta: Duration,
    pending_inertialize_cut: Option<f32>,
    inertializer: GraphInertializer,
    snapshot: Snapshot,
    dead_blend: Option<DeadBlend>,
    hot_reload_blend_duration: Duration,
    #[cfg(test)]
    last_sync_plan_passes: usize,
}
impl Default for GraphPresentation {
    fn default() -> Self {
        Self {
            transition_halflife: 0.1,
            request_halflives: BTreeMap::new(),
            update_cadence: AnimationUpdateCadence::EVERY_TICK,
            uro_tick: 0,
            uro_skipped_pose_evals: 0,
            uro_accumulated_delta: Duration::ZERO,
            pending_inertialize_cut: None,
            inertializer: GraphInertializer::default(),
            snapshot: Snapshot::new(),
            dead_blend: None,
            hot_reload_blend_duration: Duration::from_millis(150),
            #[cfg(test)]
            last_sync_plan_passes: 0,
        }
    }
}

pub(crate) fn rebase_graphs(
    event: nara_ecs::Res<nara_scene::WorldOriginRebaseEvent>,
    mut roots: nara_scene::SpatialRoots,
    mut players: nara_ecs::Query<&mut AnimationGraphPlayer, nara_ecs::Allow<nara_ecs::Disabled>>,
) {
    for mut player in &mut players {
        let AnimationGraphPlayer {
            bindings,
            presentation,
            ..
        } = &mut *player;
        presentation.inertializer.rebase(&mut roots, event.delta);
        bindings.rebase(&mut roots, event.delta, |index, shift| {
            presentation.snapshot.rebase(index, shift);
            if let Some(blend) = &mut presentation.dead_blend {
                blend.rebase(index, shift);
            }
        });
    }
}

// Removing a graph ends its ownership. A paused graph still owns its pose.
fn discard_player(
    mut world: nara_ecs::bevy_ecs::world::DeferredWorld,
    context: nara_ecs::bevy_ecs::lifecycle::HookContext,
) {
    let player = world
        .get::<AnimationGraphPlayer>(context.entity)
        .expect("discarding player");
    let heights: Vec<_> = player
        .held_fields
        .iter()
        .filter_map(|&index| {
            let field = player.bindings.field(&player.bindings, index);
            match field.native_rest {
                Some(crate::player::staging::NativeRest::CameraHeight(height)) => {
                    Some((field.target, height))
                }
                _ => None,
            }
        })
        .collect();
    for (target, height) in heights {
        if let Some(mut camera) = world.get_mut::<nara_scene::components::CameraSource>(target) {
            camera.orthographic_height = height;
        }
    }
    crate::material::discard_graph(world, context);
}

/// Read-only view of a state machine and its last committed activation.
#[derive(Clone, Copy)]
pub struct AnimationMachine<'a> {
    machine: &'a Machine,
    state: Option<&'a MachineState>,
}

#[derive(Clone)]
struct StateRequest {
    id: u64,
    state: String,
    duration: Duration,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct SyncGroupState {
    phase: f64,
    cycles: f64,
    leader_period: Duration,
}

type NotifyWindows = HashMap<GraphClipHandle, (u64, Vec<AnimNotifyStateWindow>)>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct NotifyWindowKey {
    slot: usize,
    play_id_clock: u8,
    play_id_seq: u64,
    config_rev: u64,
    window_index: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ActiveNotifyWindow {
    play_id: AnimationPlayId,
    name: String,
    start: Duration,
    end: Duration,
    last_clip_time: Duration,
}

#[derive(Clone)]
struct Playback {
    asset: ResolvedGraph,
    nodes: Vec<NodeState>,
    sync_bindings_rev: Option<u64>,
    slot_sync_groups: BTreeMap<usize, SyncGroupBinding>,
}

#[derive(Clone)]
struct ResolvedGraph {
    handle: Handle<AnimationGraph>,
    revision: AssetSlotRevision,
    graph: AnimationGraph,
    clips: Arc<[Handle<PropertyAnimationClip>]>,
    resident_clips: Option<(u64, AssetSlotRevision)>,
}

impl super::loader::RuntimeGraph {
    pub(super) fn state_clock_slot<'a>(
        &self,
        machine_path: impl Iterator<Item = &'a str>,
        state: &str,
    ) -> Result<usize, AnimationGraphError> {
        let (_, machine) = self.machine_at(machine_path).ok_or_else(|| {
            AnimationGraphError::UnknownMachine("sync group machine path not found".into())
        })?;
        let entry = machine
            .states
            .iter()
            .find(|entry| entry.name == state)
            .ok_or_else(|| AnimationGraphError::UnknownState(state.to_owned()))?;
        Ok(self.base_slot(entry.node))
    }

    pub(super) fn base_slot(&self, mut slot: usize) -> usize {
        while let Node::Layer { base, .. } = self.nodes[slot].kind {
            slot = base;
        }
        slot
    }

    fn machine_at<'a>(&self, path: impl Iterator<Item = &'a str>) -> Option<(usize, &Machine)> {
        let mut slot = self.base_slot(self.root());
        for name in path {
            let Node::Machine(machine) = &self.nodes[slot].kind else {
                return None;
            };
            slot = self.base_slot(machine.states.iter().find(|state| state.name == name)?.node);
        }
        let Node::Machine(machine) = &self.nodes[slot].kind else {
            return None;
        };
        Some((slot, machine))
    }

    fn navigation_target(
        &self,
        machine: &[String],
        state: &str,
    ) -> Result<(usize, usize), AnimationGraphError> {
        let (slot, machine) = self
            .machine_at(machine.iter().map(String::as_str))
            .ok_or_else(|| {
                AnimationGraphError::UnknownMachine(if machine.is_empty() {
                    "root".into()
                } else {
                    machine.join("/")
                })
            })?;
        let state = machine
            .states
            .iter()
            .position(|entry| entry.name == state)
            .ok_or_else(|| AnimationGraphError::UnknownState(state.to_owned()))?;
        Ok((slot, state))
    }
}

#[derive(Clone, Default, PartialEq)]
enum NodeState {
    #[default]
    New,
    Clip {
        handle: GraphClipHandle,
        play_id: AnimationPlayId,
        elapsed: Duration,
        revision: AssetSlotRevision,
    },
    Blend {
        cycles: f64,
    },
    Blend2D {
        cycles: f64,
        face: Option<usize>,
        hull_edge: Option<usize>,
    },
    Machine(MachineState),
}

impl NodeState {
    // Retain interrupted crossfade source capacity when copying clocks for a tick or preview.
    fn copy_clocks(dst: &mut Vec<Self>, src: &[Self]) {
        dst.resize(src.len(), Self::New);
        for (target, source) in dst.iter_mut().zip(src) {
            match (target, source) {
                (Self::Machine(target), Self::Machine(source)) => {
                    target.current = source.current;
                    target.age = source.age;
                    target.cycles = source.cycles;
                    target.fade.elapsed = source.fade.elapsed;
                    target.fade.duration = source.fade.duration;
                    target.fade.sources.clone_from(&source.fade.sources);
                }
                (target, source) => *target = source.clone(),
            }
        }
    }
}

#[derive(Clone, Default, PartialEq)]
struct MachineState {
    current: usize,
    age: Duration,
    cycles: f64,
    fade: Fade,
}

#[derive(Clone, Default, PartialEq)]
struct Fade {
    sources: Vec<(usize, f64)>,
    elapsed: Duration,
    duration: Duration,
}

impl Fade {
    fn progress(&self) -> f64 {
        if self.duration.is_zero() {
            1.0
        } else {
            self.elapsed.as_secs_f64() / self.duration.as_secs_f64()
        }
    }

    fn interrupt(&mut self, current: usize) {
        let progress = self.progress();
        for (_, weight) in &mut self.sources {
            *weight *= 1.0 - progress;
        }
        if let Some((_, weight)) = self.sources.iter_mut().find(|(index, _)| *index == current) {
            *weight += progress;
        } else if progress > 0.0 {
            self.sources.push((current, progress));
        }
        self.sources.retain(|&(_, weight)| weight > 0.0);
    }
}

pub(crate) type ActiveGraphs = QueryState<Entity, With<AnimationGraphPlayer>>;

#[derive(Default)]
pub(crate) struct TickScratch {
    // Only the main scratch owns a planning buffer. Its isolated traversal never nests.
    sync_scratch: Option<Box<TickScratch>>,
    #[cfg(feature = "authoring")]
    preview_weights: Option<HashMap<usize, [(usize, f64); 3]>>,
    #[cfg(feature = "authoring")]
    preview_stack: Vec<(usize, f64)>,
    #[cfg(feature = "authoring")]
    preview_sources: Vec<f64>,
    entities: Vec<Entity>,
    nodes: Vec<NodeState>,
    parameters: Vec<Option<AnimParam>>,
    consumed: Vec<bool>,
    machine_triggers: HashSet<(usize, usize)>,
    visited_machines: Vec<bool>,
    navigation: HashMap<usize, (u64, usize, Duration, Option<f32>)>,
    resolved_requests: Vec<u64>,
    slot_sync_groups: BTreeMap<usize, SyncGroupBinding>,
    sync_groups: BTreeMap<String, SyncGroupState>,
    sync_group_plans: evaluate::SyncGroupPlanSet,
    next_sync_group_plans: evaluate::SyncGroupPlanSet,
    sync_plan_pool: Vec<(String, evaluate::SyncGroupPlan)>,
    sync_participants: Vec<(String, Vec<evaluate::Participant>)>,
    sync_boundaries: Vec<Duration>,
    #[cfg(test)]
    sync_plan_passes: usize,
    active_notify_windows: BTreeMap<NotifyWindowKey, ActiveNotifyWindow>,
    visited_notify_keys: HashSet<NotifyWindowKey>,
    notify_state_events: BinaryHeap<QueuedEvent<AnimNotifyStateEvent>>,
    notify_event_order: usize,
    notify_scans: usize,
    inertialize_cut: Option<f32>,
    staged_property: Option<inertialize::PropertySpring>,
    snapshot: Snapshot,
    pending_bindings: Bindings,
    despawned_targets: Vec<Entity>,
    binding_remap: Vec<Option<usize>>,
    held_fields: Vec<usize>,
    unavailable_restores: Vec<usize>,
    field_order: Vec<usize>,
    property_scratch: inertialize::PropertyScratch,
    poses: PoseScratch,
    motions: MotionScratch,
    masks: Vec<usize>,
    influences: Vec<Influence>,
    events: BinaryHeap<QueuedEvent<AnimationEvent>>,
    state_events: BinaryHeap<QueuedEvent<AnimationStateEvent>>,
    state_event_order: usize,
    clock: SimClock,
    last_play_id: u64,
    samples: Vec<(usize, KeyframeValue)>,
    deferred_restores: Vec<usize>,
    #[cfg(feature = "skeletal-3d")]
    skeletal_mask_entity: Option<Entity>,
    #[cfg(feature = "skeletal-3d")]
    skeletal_mask_lookup: nara_ecs::bevy_ecs::entity::EntityHashMap<usize>,
    #[cfg(feature = "skeletal-3d")]
    skeletal_mask_weights: Vec<f32>,
    #[cfg(feature = "skeletal-3d")]
    skeletal_targets: Vec<(usize, Entity)>,
    #[cfg(feature = "skeletal-3d")]
    root_chain: HashSet<Entity>,
    #[cfg(feature = "skeletal-3d")]
    display_locals: Vec<afterpose::Transform>,
    // Single-entry cache for unbound graph clips. Compiled layouts own their rest poses.
    #[cfg(feature = "skeletal-3d")]
    identity_rest: Option<(std::sync::Arc<[afterpose::Transform]>, prepose::LocalPose)>,
}

struct QueuedEvent<T> {
    order: (Duration, usize),
    event: T,
}

impl<T> PartialEq for QueuedEvent<T> {
    fn eq(&self, other: &Self) -> bool {
        self.order == other.order
    }
}

impl<T> Eq for QueuedEvent<T> {}

impl<T> PartialOrd for QueuedEvent<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T> Ord for QueuedEvent<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.order.cmp(&other.order)
    }
}

impl TickScratch {
    fn deactivate_subtree(
        &mut self,
        graph: &super::loader::RuntimeGraph,
        slot: usize,
        entity: Entity,
        time: Duration,
    ) {
        let subtree = graph.nodes[slot].start..=slot;
        // Postorder visits the active descendants before their containing machine.
        for index in subtree.clone() {
            if let NodeState::Machine(state) = &self.nodes[index]
                && let Node::Machine(machine) = &graph.nodes[index].kind
            {
                self.queue_state_events(
                    entity,
                    &machine.states[state.current],
                    AnimationStateEventKind::Exit,
                    time,
                );
            }
        }
        self.nodes[subtree.clone()].fill(NodeState::New);
        self.visited_machines[subtree.clone()].fill(false);
        self.notify_scans += self.active_notify_windows.len();
        if self.notify_scans > NOTIFY_SCANS_PER_TICK {
            return;
        }
        self.end_windows(entity, time, |key, _| subtree.contains(&key.slot));
    }

    // BTreeMap extraction preserves slot/play/config/window order for simultaneous ends.
    fn end_windows(
        &mut self,
        entity: Entity,
        time: Duration,
        mut should_end: impl FnMut(&NotifyWindowKey, &HashSet<NotifyWindowKey>) -> bool,
    ) {
        let mut active = std::mem::take(&mut self.active_notify_windows);
        let visited = std::mem::take(&mut self.visited_notify_keys);
        for (_, window) in active.extract_if(.., |key, _| should_end(key, &visited)) {
            self.queue_notify_state_event(
                time,
                AnimNotifyStateEvent {
                    entity,
                    clock: self.clock,
                    play_id: window.play_id,
                    name: window.name,
                    phase: super::AnimNotifyStatePhase::End,
                    clip_time: window.last_clip_time,
                    normalized_time: notify_normalized_time(
                        window.last_clip_time,
                        window.start,
                        window.end,
                    ),
                },
            );
        }
        self.visited_notify_keys = visited;
        self.active_notify_windows = active;
    }

    pub(super) fn queue_notify_state_event(&mut self, time: Duration, event: AnimNotifyStateEvent) {
        let order = (time, self.notify_event_order);
        if self.notify_state_events.len() == NOTIFY_EVENTS_PER_TICK {
            self.notify_event_order = NOTIFY_EVENTS_PER_TICK + 1;
            return;
        }
        self.notify_event_order += 1;
        self.notify_state_events.push(QueuedEvent { order, event });
    }

    fn queue_state_events(
        &mut self,
        entity: Entity,
        state: &State,
        kind: AnimationStateEventKind,
        time: Duration,
    ) {
        let events = match kind {
            AnimationStateEventKind::Enter => &state.on_enter,
            AnimationStateEventKind::Exit => &state.on_exit,
        };
        for name in events {
            let order = (time, self.state_event_order);
            if self.state_events.len() == STATE_EVENTS_PER_TICK {
                if self
                    .state_events
                    .peek()
                    .is_some_and(|last| last.order <= order)
                {
                    break;
                }
                self.state_events.pop();
            }
            self.state_event_order += 1;
            self.state_events.push(QueuedEvent {
                order,
                event: AnimationStateEvent {
                    entity,
                    clock: self.clock,
                    state: state.name.clone(),
                    kind,
                    name: name.clone(),
                },
            });
        }
    }
}

enum EvalError {
    Pending,
    Failed(AnimationGraphError),
}

impl From<AnimationGraphError> for EvalError {
    fn from(error: AnimationGraphError) -> Self {
        Self::Failed(error)
    }
}

impl From<PropertyAnimationError> for EvalError {
    fn from(error: PropertyAnimationError) -> Self {
        AnimationGraphError::from(error).into()
    }
}

pub(super) fn notify_normalized_time(clip_time: Duration, start: Duration, end: Duration) -> f32 {
    let span = end.saturating_sub(start).as_secs_f64();
    if span <= 0.0 {
        return 1.0;
    }
    (clip_time.saturating_sub(start).as_secs_f64() / span).clamp(0.0, 1.0) as f32
}
