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
    AnimParam, AnimationEvent, AnimationGraph, AnimationGraphError, AnimationPlayId,
    AnimationStateEvent, AnimationStateEventKind, RootMotion3d, RootMotionDelta,
    definition::{MAX_NAME_BYTES, MAX_NODES, Machine, State},
    loader::RuntimeNode as Node,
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
use nara_scene::spatial::Transform3d;

mod assets;
mod evaluate;
mod reload;
#[cfg(test)]
#[path = "../../tests/unit/animation/graph/playback/tests.rs"]
mod tests;

use assets::{Candidate, request_clips, resolve_graph};
use evaluate::{Evaluation, Influence};
use reload::{DeadBlend, Snapshot};

fn machine_path(path: &str) -> impl Iterator<Item = &str> {
    let mut segments = path.split('/');
    if path == "root" || path.starts_with("root/") {
        segments.next();
    }
    segments
}

const STATE_EVENTS_PER_TICK: usize = 1024;

/// Advances an independent instance of a shared animation graph.
/// On the same entity, this player owns sampling while a property player is suspended.
#[derive(Component, Clone)]
pub struct AnimationGraphPlayer {
    graph: Handle<AnimationGraph>,
    pub clock: SimClock,
    parameters: BTreeMap<String, AnimParam>,
    navigation: BTreeMap<Vec<String>, StateRequest>,
    next_request: u64,
    marker_threshold: f32,
    marker_overlays: HashMap<Handle<PropertyAnimationClip>, Vec<PropertyMarker>>,
    playing: bool,
    sampling: bool,
    runtime: Option<Playback>,
    candidate: Option<Candidate>,
    snapshot: Snapshot,
    dead_blend: Option<DeadBlend>,
    hot_reload_blend_duration: Duration,
    bindings: Bindings,
    layer_only: Vec<usize>,
    error: Option<AnimationGraphError>,
}

impl AnimationGraphPlayer {
    #[must_use]
    pub fn new(graph: Handle<AnimationGraph>) -> Self {
        Self {
            graph,
            clock: SimClock::Fixed,
            parameters: BTreeMap::new(),
            navigation: BTreeMap::new(),
            next_request: 0,
            marker_threshold: 0.5,
            marker_overlays: HashMap::new(),
            playing: true,
            sampling: false,
            runtime: None,
            candidate: None,
            snapshot: Snapshot::new(),
            dead_blend: None,
            hot_reload_blend_duration: Duration::from_millis(150),
            bindings: Bindings::new(),
            layer_only: Vec::new(),
            error: None,
        }
    }

    #[must_use]
    pub const fn graph(&self) -> Handle<AnimationGraph> {
        self.graph
    }

    /// Starts another graph with its authored parameter defaults.
    pub fn play(&mut self, graph: Handle<AnimationGraph>) {
        self.graph = graph;
        self.parameters.clear();
        self.restart();
    }

    /// Starts from the initial state, keeping overrides and armed triggers.
    pub fn restart(&mut self) {
        self.runtime = None;
        self.navigation.clear();
        self.candidate = None;
        self.snapshot = Snapshot::new();
        self.dead_blend = None;
        self.playing = true;
        self.sampling = false;
        self.error = None;
    }

    pub fn pause(&mut self) {
        self.playing = false;
    }

    pub fn resume(&mut self) {
        self.playing = true;
    }

    /// Overrides a parameter or arms a trigger. Before the graph first evaluates, name and
    /// type are checked when it becomes resident. Use `clear_parameter` to restore the default.
    pub fn set_parameter(
        &mut self,
        name: impl AsRef<str>,
        value: AnimParam,
    ) -> Result<(), AnimationGraphError> {
        let name = name.as_ref();
        if name.is_empty() || !value.is_finite() {
            return Err(AnimationGraphError::ParameterValue(name.to_owned()));
        }
        if let Some(runtime) = &self.runtime {
            runtime.asset.graph.0.parameter(name, value)?;
        }
        if let Some(previous) = self.parameters.get_mut(name) {
            *previous = value;
        } else {
            self.parameters.insert(name.to_owned(), value);
        }
        Ok(())
    }

    pub fn clear_parameter(&mut self, name: &str) {
        self.parameters.remove(name);
    }

    pub fn trigger_param(&mut self, name: impl AsRef<str>) -> Result<(), AnimationGraphError> {
        self.set_parameter(name, AnimParam::Trigger)
    }

    /// Inspects a resident machine. Use `root` for the base machine and state paths such as
    /// `Combat/Melee` for machines nested in those states. Layer nodes expose their base input.
    #[must_use]
    pub fn machine(&self, name: &str) -> Option<AnimationMachine<'_>> {
        self.inspect_machine(machine_path(name))
    }

    /// Each segment is a literal state name, including any `/` or `root`. `&[]` selects the root.
    #[must_use]
    pub fn machine_segments(&self, path: &[&str]) -> Option<AnimationMachine<'_>> {
        self.inspect_machine(path.iter().copied())
    }

    fn inspect_machine<'a>(
        &self,
        path: impl Iterator<Item = &'a str>,
    ) -> Option<AnimationMachine<'_>> {
        let runtime = self.runtime.as_ref()?;
        let (slot, machine) = runtime.asset.graph.0.machine_at(path)?;
        let state = match &runtime.nodes[slot] {
            NodeState::Machine(state) => Some(state),
            _ => None,
        };
        Some(AnimationMachine { machine, state })
    }

    /// Requests a cut to a state the next time the machine samples successfully.
    pub fn travel_state(&mut self, machine: &str, state: &str) -> Result<(), AnimationGraphError> {
        self.cross_fade_state(machine, state, Duration::ZERO)
    }

    /// Requests a transition by name. The most recent request for a machine takes precedence.
    /// An inactive nested machine retains its request until it samples. The current state is a no-op.
    pub fn cross_fade_state(
        &mut self,
        machine: &str,
        state: &str,
        duration: Duration,
    ) -> Result<(), AnimationGraphError> {
        self.request_state(machine_path(machine), state, duration)
    }

    /// Requests a cut using literal state names as in [`Self::machine_segments`].
    pub fn travel_state_segments(
        &mut self,
        path: &[&str],
        state: &str,
    ) -> Result<(), AnimationGraphError> {
        self.cross_fade_state_segments(path, state, Duration::ZERO)
    }

    /// Requests a blend using literal state names as in [`Self::machine_segments`].
    pub fn cross_fade_state_segments(
        &mut self,
        path: &[&str],
        state: &str,
        duration: Duration,
    ) -> Result<(), AnimationGraphError> {
        self.request_state(path.iter().copied(), state, duration)
    }

    fn request_state<'a>(
        &mut self,
        path: impl Iterator<Item = &'a str>,
        state: &str,
        duration: Duration,
    ) -> Result<(), AnimationGraphError> {
        let mut machine = Vec::new();
        for segment in path {
            if segment.is_empty() || segment.len() > MAX_NAME_BYTES || machine.len() == MAX_NODES {
                return Err(AnimationGraphError::InvalidGraph(
                    "invalid state machine path",
                ));
            }
            machine.push(segment.to_owned());
        }
        if state.is_empty() || state.len() > MAX_NAME_BYTES {
            return Err(AnimationGraphError::InvalidStateName(state.to_owned()));
        }
        if let Some(runtime) = &self.runtime {
            runtime.asset.graph.0.navigation_target(&machine, state)?;
        }
        if self.navigation.len() == MAX_NODES && !self.navigation.contains_key(&machine) {
            return Err(AnimationGraphError::TransitionLimit);
        }
        self.next_request = self.next_request.wrapping_add(1);
        self.navigation.insert(
            machine,
            StateRequest {
                id: self.next_request,
                state: state.to_owned(),
                duration,
            },
        );
        Ok(())
    }

    /// Sets the minimum positive clip influence at the moment a crossed marker is emitted.
    pub fn set_marker_threshold(&mut self, weight: f32) -> Result<(), AnimationGraphError> {
        if !(0.0..=1.0).contains(&weight) {
            return Err(AnimationGraphError::InvalidMarkerThreshold);
        }
        self.marker_threshold = weight;
        Ok(())
    }

    /// Replaces this player's runtime marker track for `clip`. Every activation of that clip
    /// visits the combined tracks on its own clock and with its own play ID. Equal markers
    /// appear once. Markers beyond the resident clip's duration are skipped, including after
    /// reload. Replacing the overlay takes effect on the next sample at the current playhead.
    pub fn set_marker_overlay(
        &mut self,
        clip: Handle<PropertyAnimationClip>,
        mut markers: Vec<PropertyMarker>,
    ) -> Result<(), PropertyAnimationClipError> {
        validate_markers(&mut markers, Duration::from_nanos(u64::MAX))?;
        if markers.is_empty() {
            self.marker_overlays.remove(&clip);
        } else {
            self.marker_overlays.insert(clip, markers);
        }
        Ok(())
    }

    /// Returns the play IDs of the clip nodes with committed samples for this activation.
    /// A graph can play the same clip on several layers at once.
    pub fn clip_play_ids(
        &self,
        clip: Handle<PropertyAnimationClip>,
    ) -> impl Iterator<Item = AnimationPlayId> + '_ {
        self.runtime
            .iter()
            .flat_map(|runtime| &runtime.nodes)
            .filter_map(move |node| match node {
                NodeState::Clip {
                    handle, play_id, ..
                } if *handle == clip => Some(*play_id),
                _ => None,
            })
    }

    /// Sets the duration of the next graph reload's pose offset. Zero applies an immediate cut.
    pub fn set_hot_reload_blend_duration(&mut self, duration: Duration) {
        self.hot_reload_blend_duration = duration;
    }

    /// The committed state of the root state machine, including its crossfade destination.
    /// Layer nodes expose the state machine of their base input.
    #[must_use]
    pub fn current_state(&self) -> Option<&str> {
        self.machine("root")?.current_state()
    }

    /// Elapsed graph time in the current state reported by [`Self::current_state`].
    #[must_use]
    pub fn state_elapsed(&self) -> Option<Duration> {
        self.machine("root")?.state_elapsed()
    }

    /// Reads the active value for a resident graph parameter. An unarmed trigger returns `None`.
    #[must_use]
    pub fn parameter(&self, name: &str) -> Option<AnimParam> {
        if let Some(value) = self.parameters.get(name) {
            return Some(*value);
        }
        let parameters = self.runtime.as_ref()?.asset.graph.parameters();
        let index = parameters
            .binary_search_by(|parameter| parameter.name.as_str().cmp(name))
            .ok()?;
        let value = parameters[index].default;
        (value != AnimParam::Trigger).then_some(value)
    }

    #[must_use]
    pub const fn error(&self) -> Option<&AnimationGraphError> {
        self.error.as_ref()
    }
}

/// Read-only view of a state machine and its last committed activation.
#[derive(Clone, Copy)]
pub struct AnimationMachine<'a> {
    machine: &'a Machine,
    state: Option<&'a MachineState>,
}

impl<'a> AnimationMachine<'a> {
    #[must_use]
    pub fn current_state(self) -> Option<&'a str> {
        Some(self.machine.states[self.state?.current].name.as_str())
    }

    #[must_use]
    pub fn state_elapsed(self) -> Option<Duration> {
        Some(self.state?.age)
    }

    pub fn states(self) -> impl Iterator<Item = &'a str> {
        self.machine.states.iter().map(|state| state.name.as_str())
    }
}

#[derive(Clone)]
struct StateRequest {
    id: u64,
    state: String,
    duration: Duration,
}

#[derive(Clone)]
struct Playback {
    asset: ResolvedGraph,
    nodes: Vec<NodeState>,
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
    fn base_slot(&self, mut slot: usize) -> usize {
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

#[derive(Default)]
enum NodeState {
    #[default]
    New,
    Clip {
        handle: Handle<PropertyAnimationClip>,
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

impl Clone for NodeState {
    fn clone(&self) -> Self {
        match self {
            Self::New => Self::New,
            Self::Clip {
                handle,
                play_id,
                elapsed,
                revision,
            } => Self::Clip {
                handle: *handle,
                play_id: *play_id,
                elapsed: *elapsed,
                revision: revision.clone(),
            },
            Self::Blend { cycles } => Self::Blend { cycles: *cycles },
            Self::Blend2D {
                cycles,
                face,
                hull_edge,
            } => Self::Blend2D {
                cycles: *cycles,
                face: *face,
                hull_edge: *hull_edge,
            },
            Self::Machine(machine) => Self::Machine(machine.clone()),
        }
    }

    fn clone_from(&mut self, source: &Self) {
        match (self, source) {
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

#[derive(Clone, Default)]
struct MachineState {
    current: usize,
    age: Duration,
    cycles: f64,
    fade: Fade,
}

#[derive(Clone, Default)]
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
    entities: Vec<Entity>,
    nodes: Vec<NodeState>,
    parameters: Vec<Option<AnimParam>>,
    consumed: Vec<bool>,
    machine_triggers: HashSet<(usize, usize)>,
    visited_machines: Vec<bool>,
    navigation: HashMap<usize, (u64, usize, Duration)>,
    resolved_requests: Vec<u64>,
    pending_bindings: Bindings,
    despawned_targets: Vec<Entity>,
    binding_remap: Vec<Option<usize>>,
    layer_only: Vec<usize>,
    restoring: Vec<usize>,
    field_order: Vec<usize>,
    poses: PoseScratch,
    motions: MotionScratch,
    masks: Vec<usize>,
    influences: Vec<Influence>,
    events: BinaryHeap<QueuedEvent<AnimationEvent>>,
    ordered_events: Vec<AnimationEvent>,
    state_events: BinaryHeap<QueuedEvent<AnimationStateEvent>>,
    ordered_state_events: Vec<AnimationStateEvent>,
    state_event_order: usize,
    clock: SimClock,
    last_play_id: u64,
    samples: Vec<(usize, KeyframeValue)>,
    deferred_restores: Vec<usize>,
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
        self.visited_machines[subtree].fill(false);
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

pub(crate) fn advance_fixed(
    world: &mut World,
    query: &mut ActiveGraphs,
    scratch: Local<TickScratch>,
) {
    let deltas = ClockDeltas::fixed(world);
    advance(world, query, scratch, deltas);
}

pub(crate) fn advance_frame(
    world: &mut World,
    query: &mut ActiveGraphs,
    scratch: Local<TickScratch>,
) {
    let deltas = ClockDeltas::frame(world);
    advance(world, query, scratch, deltas);
}

fn advance(
    world: &mut World,
    query: &mut ActiveGraphs,
    mut scratch: Local<TickScratch>,
    deltas: ClockDeltas,
) {
    let scratch = &mut *scratch;
    scratch.entities.clear();
    scratch.entities.extend(query.iter(world));
    scratch.entities.sort_unstable();
    for index in 0..scratch.entities.len() {
        let entity = scratch.entities[index];
        let Some(player) = world.get::<AnimationGraphPlayer>(entity) else {
            continue;
        };
        let clock = player.clock;
        let Some(delta) = deltas.get(clock) else {
            continue;
        };

        scratch.despawned_targets.clear();
        scratch
            .despawned_targets
            .extend(player.bindings.despawned(world, entity));
        if !scratch.despawned_targets.is_empty() {
            let Some(mut cached) = world.get_mut::<AnimationGraphPlayer>(entity) else {
                continue;
            };
            let cached = cached.bypass_change_detection();
            cached
                .bindings
                .remove_despawned(&scratch.despawned_targets, &mut scratch.binding_remap);
            cached.layer_only.retain_mut(|index| {
                let Some(retained) = scratch.binding_remap[*index] else {
                    return false;
                };
                *index = retained;
                true
            });
            cached.snapshot.remap(&scratch.binding_remap);
            if let Some(blend) = &mut cached.dead_blend {
                blend.remap(&scratch.binding_remap);
            }
        }

        let mut motion = RootMotionDelta::IDENTITY;
        if world
            .get::<AnimationGraphPlayer>(entity)
            .is_some_and(|player| player.playing)
        {
            match prepare_tick(world, entity, scratch, delta) {
                Ok(tick) => motion = commit(world, entity, tick, scratch),
                Err(EvalError::Pending) => {}
                Err(EvalError::Failed(error)) => {
                    if let Some(mut player) = world.get_mut::<AnimationGraphPlayer>(entity) {
                        player.error = Some(error);
                    }
                }
            }
            scratch.pending_bindings.clear();
        }
        if let Some(mut root) = world.get_mut::<RootMotion3d>(entity) {
            if clock == SimClock::Fixed {
                root.bypass_change_detection().stage_fixed(motion);
            } else if root.delta() != motion {
                root.set_delta(motion);
            }
        }
    }
}

fn commit(
    world: &mut World,
    entity: Entity,
    tick: PreparedTick,
    scratch: &mut TickScratch,
) -> RootMotionDelta {
    let Some(mut player) = world.get_mut::<AnimationGraphPlayer>(entity) else {
        return RootMotionDelta::IDENTITY;
    };
    player.bypass_change_detection().sampling = true;
    let clock = player.clock;
    // A component hook can restart, replace, or remove the player during a prepared write.
    let result = commit_properties(world, tick.writes, false, |world| {
        world
            .get::<AnimationGraphPlayer>(entity)
            .is_some_and(|player| player.sampling && player.clock == clock && player.playing)
    });
    if !matches!(result, Ok(true)) {
        if let Some(mut player) = world.get_mut::<AnimationGraphPlayer>(entity)
            && player.sampling
        {
            player.sampling = false;
            player.error = Some(match result {
                Err(error) => error.into(),
                _ => AnimationGraphError::PoseCommitInterrupted,
            });
        }
        return RootMotionDelta::IDENTITY;
    }
    let Some(player) = world.get::<AnimationGraphPlayer>(entity) else {
        return RootMotionDelta::IDENTITY;
    };
    let snapshot = player.snapshot.capture(
        world,
        player.bindings.with_pending(&scratch.pending_bindings),
        &scratch.samples,
        tick.delta,
    );
    let Some(mut player) = world.get_mut::<AnimationGraphPlayer>(entity) else {
        return RootMotionDelta::IDENTITY;
    };
    player.sampling = false;
    player.error = tick.reload_error;
    if tick.swapping {
        player
            .parameters
            .retain(|name, value| tick.asset.graph.0.parameter(name, *value).is_ok());
    }
    for (parameter, &consumed) in tick.asset.graph.0.parameters.iter().zip(&scratch.consumed) {
        if consumed {
            player.parameters.remove(&parameter.name);
        }
    }
    if !scratch.resolved_requests.is_empty() {
        scratch.resolved_requests.sort_unstable();
        player.navigation.retain(|_, request| {
            scratch
                .resolved_requests
                .binary_search(&request.id)
                .is_err()
        });
    }
    player.bindings.commit(&mut scratch.pending_bindings);
    std::mem::swap(&mut player.layer_only, &mut scratch.layer_only);
    if tick.installing {
        player.candidate = None;
    }
    player.snapshot = snapshot;
    player.dead_blend = tick.blend;
    let runtime = player.runtime.get_or_insert_with(|| Playback {
        asset: tick.asset.clone(),
        nodes: Vec::new(),
    });
    runtime.asset = tick.asset;
    std::mem::swap(&mut runtime.nodes, &mut scratch.nodes);
    world.resource_mut::<AnimationIds>().graph[clock as usize] = scratch.last_play_id;
    while let Some(queued) = scratch.events.pop() {
        scratch.ordered_events.push(queued.event);
    }
    for event in scratch.ordered_events.drain(..).rev() {
        crate::events::emit(world, clock, event);
    }
    while let Some(queued) = scratch.state_events.pop() {
        scratch.ordered_state_events.push(queued.event);
    }
    for event in scratch.ordered_state_events.drain(..).rev() {
        crate::events::emit(world, clock, event);
    }
    tick.motion
}

struct PreparedTick {
    asset: ResolvedGraph,
    motion: RootMotionDelta,
    writes: Vec<CommitProperty>,
    delta: Duration,
    installing: bool,
    swapping: bool,
    blend: Option<DeadBlend>,
    reload_error: Option<AnimationGraphError>,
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

fn prepare_tick(
    world: &mut World,
    entity: Entity,
    scratch: &mut TickScratch,
    delta: Duration,
) -> Result<PreparedTick, EvalError> {
    let candidate = resolve_graph(world, entity);
    let player = world
        .get::<AnimationGraphPlayer>(entity)
        .ok_or(EvalError::Pending)?;
    let failure = match candidate {
        Ok(Some(asset)) => match prepare(world, entity, player, &asset, scratch, delta, true) {
            Ok(tick) => return Ok(tick),
            Err(error) => error,
        },
        Ok(None) => return prepare_current(world, entity, scratch, delta),
        Err(error) => error,
    };
    if player.runtime.is_none()
        || world
            .resource::<Assets<AnimationGraph>>()
            .get(player.graph)
            .is_none()
    {
        return Err(failure);
    }
    let diagnostic = match failure {
        EvalError::Pending => AnimationGraphError::ReloadPending,
        EvalError::Failed(error) => error,
    };
    match prepare_current(world, entity, scratch, delta) {
        Ok(mut tick) => {
            tick.reload_error = Some(diagnostic);
            Ok(tick)
        }
        Err(_) => Err(diagnostic.into()),
    }
}

fn prepare_current(
    world: &mut World,
    entity: Entity,
    scratch: &mut TickScratch,
    delta: Duration,
) -> Result<PreparedTick, EvalError> {
    let mut asset = world
        .get::<AnimationGraphPlayer>(entity)
        .and_then(|player| player.runtime.as_ref())
        .ok_or(EvalError::Pending)?
        .asset
        .clone();
    let stamp = assets::clip_stamp(world);
    let preload = if stamp.is_some() && asset.resident_clips == stamp {
        Ok(())
    } else {
        let result = request_clips(world, &asset);
        asset.resident_clips = if result.is_ok() && assets::all_resident(world, &asset.clips) {
            stamp
        } else {
            None
        };
        result
    };
    let player = world
        .get::<AnimationGraphPlayer>(entity)
        .ok_or(EvalError::Pending)?;
    match prepare(world, entity, player, &asset, scratch, delta, false) {
        Ok(mut tick) => {
            if let Err(EvalError::Failed(error)) = preload {
                tick.reload_error = Some(error);
            }
            Ok(tick)
        }
        Err(EvalError::Pending) => Err(preload.err().unwrap_or(EvalError::Pending)),
        Err(error) => Err(error),
    }
}

fn prepare(
    world: &World,
    entity: Entity,
    player: &AnimationGraphPlayer,
    asset: &ResolvedGraph,
    scratch: &mut TickScratch,
    delta: Duration,
    installing: bool,
) -> Result<PreparedTick, EvalError> {
    let data = &asset.graph.0;
    let swapping = installing && player.runtime.is_some();
    scratch.clock = player.clock;
    scratch.last_play_id = world.resource::<AnimationIds>().graph[player.clock as usize];
    scratch.pending_bindings.clear();
    scratch.state_events.clear();
    scratch.state_event_order = 0;
    if !installing && let Some(runtime) = &player.runtime {
        scratch.nodes.clone_from(&runtime.nodes);
    } else {
        scratch.nodes.clear();
        scratch.nodes.resize(data.nodes.len(), NodeState::New);
        if let Some(previous) = &player.runtime {
            reload::migrate_states(previous, data, entity, scratch);
        }
    }

    scratch.parameters.clear();
    scratch.parameters.resize(data.parameters.len(), None);
    scratch.consumed.clear();
    scratch.consumed.resize(data.parameters.len(), false);
    scratch.machine_triggers.clear();
    scratch.visited_machines.clear();
    scratch.visited_machines.resize(data.nodes.len(), false);
    scratch.navigation.clear();
    scratch.resolved_requests.clear();
    let mut navigation_error = None;
    for (name, request) in &player.navigation {
        match data.navigation_target(name, &request.state) {
            Ok((slot, state)) => {
                scratch
                    .navigation
                    .insert(slot, (request.id, state, request.duration));
            }
            Err(error) => {
                navigation_error.get_or_insert(error);
                scratch.resolved_requests.push(request.id);
            }
        }
    }
    scratch.motions.clear();
    scratch.masks.clear();
    scratch.influences.clear();
    scratch.events.clear();
    for (name, &value) in &player.parameters {
        match data.parameter(name, value) {
            Ok(index) => scratch.parameters[index] = Some(value),
            Err(_) if swapping => {}
            Err(error) => return Err(error.into()),
        }
    }
    let root = if let Some(motion) = world.get::<RootMotion3d>(entity) {
        let target = match motion.root() {
            Some(root) => scene_target(world, entity, root)?.1,
            None => entity,
        };
        Some(
            RootMotionContext::new(world, entity, target, motion.mode())
                .ok_or(AnimationGraphError::InvalidRootMotionBasis)?,
        )
    } else {
        None
    };

    let mut pose = Evaluation::new(world, entity, player, asset, root, scratch).evaluate(delta)?;
    let motion = pose
        .motion
        .map_or_else(RootMotionDelta::default, Motion::delta);
    let fields = player.bindings.with_pending(&scratch.pending_bindings);
    scratch.restoring.clear();
    for &index in &player.layer_only {
        let field = fields.field(index);
        if pose.covers(index, fields)
            || (swapping && player.snapshot.contains(index))
            || root.is_some_and(|root| {
                root.extracts_full_pose(field.target, &field.component, &field.path)
            })
        {
            continue;
        }
        let rest = field.rest()?;
        if read_rest_property(world, field.target, &field.component, &field.path, rest).is_ok() {
            pose.fields
                .insert(index, Sample::new(rest.clone(), rest.clone(), None));
            scratch.restoring.push(index);
        }
    }
    let planar_owner = root
        .filter(|root| root.keeps_owner_plane())
        .and_then(|_| world.get::<Transform3d>(entity));
    preserve_planar_pose(&mut pose, fields, entity, planar_owner);
    let prepared = (|| {
        let blend = if swapping {
            // Validate the destination before the outgoing pose can hide a rejected write.
            stage_pose(world, player, scratch, &pose)?;
            let fields = player.bindings.with_pending(&scratch.pending_bindings);
            DeadBlend::start(
                world,
                &mut pose,
                fields,
                &player.snapshot,
                player.hot_reload_blend_duration,
                root,
            )?
        } else if let Some(blend) = player.dead_blend.clone() {
            blend.step(
                world,
                &mut pose,
                player.bindings.with_pending(&scratch.pending_bindings),
                delta,
                root,
            )?
        } else {
            None
        };
        if swapping || player.dead_blend.is_some() {
            preserve_planar_pose(
                &mut pose,
                player.bindings.with_pending(&scratch.pending_bindings),
                entity,
                planar_owner,
            );
        }
        let writes = stage_pose(world, player, scratch, &pose)?;
        Ok(PreparedTick {
            asset: asset.clone(),
            motion,
            writes,
            delta,
            installing,
            swapping,
            blend,
            reload_error: navigation_error,
        })
    })();
    scratch.poses.recycle(pose);
    prepared
}

fn preserve_planar_pose(
    pose: &mut Pose,
    fields: super::pose::BindingFields<'_>,
    entity: Entity,
    owner: Option<&Transform3d>,
) {
    if let Some(owner) = owner {
        for (&index, sample) in &mut pose.fields {
            let field = fields.field(index);
            if field.target == entity && field.component.as_str() == Transform3d::COMPONENT_ID {
                preserve_owner_plane(owner, &field.path, &mut sample.value);
            }
        }
    }
}

fn stage_pose(
    world: &World,
    player: &AnimationGraphPlayer,
    scratch: &mut TickScratch,
    pose: &Pose,
) -> Result<Vec<CommitProperty>, EvalError> {
    let fields = player.bindings.with_pending(&scratch.pending_bindings);
    scratch.layer_only.clear();
    scratch.deferred_restores.clear();
    scratch.field_order.clear();
    scratch.field_order.extend(pose.fields.keys().copied());
    scratch
        .field_order
        .sort_unstable_by(|&a, &b| fields.field(a).key().cmp(&fields.field(b).key()));
    let samples = scratch.field_order.iter().map(|&index| {
        let field = fields.field(index);
        PropertySample {
            target: index,
            component: &field.component,
            path: &field.path,
            value: Cow::Borrowed(&pose.fields[&index].value),
        }
    });
    scratch.layer_only.extend(
        scratch
            .field_order
            .iter()
            .copied()
            .filter(|index| pose.fields[index].uses_rest),
    );
    let writes = stage_properties(
        world,
        samples,
        |_, index| Ok(Some(fields.field(index).target)),
        |index| {
            if scratch.restoring.contains(&index) {
                // An inactive layer can restore after hydration while the base keeps playing.
                scratch.layer_only.push(index);
                scratch.deferred_restores.push(index);
                true
            } else {
                false
            }
        },
    )?
    .ok_or(EvalError::Pending)?;
    scratch.samples.clear();
    scratch.samples.extend(
        scratch
            .field_order
            .iter()
            .filter(|&&index| {
                let field = fields.field(index);
                !scratch.deferred_restores.contains(&index)
                    && !nara_scene::cooked::skipped_component(world, field.target, &field.component)
            })
            .map(|&index| (index, pose.fields[&index].value.clone())),
    );
    Ok(writes)
}

impl nara_app::FixedCheckpoint for AnimationGraphPlayer {
    const KEY: &'static str = "nara.graph.v1";
    fn fixed(&self) -> bool {
        self.clock == SimClock::Fixed
    }
    fn related(&self, w: &World, e: Entity, out: &mut Vec<Entity>) {
        crate::checkpoint::targets(w, e, out);
        out.extend(self.bindings.targets());
        if let Some(graph) = w.resource::<Assets<AnimationGraph>>().get(self.graph) {
            for entry in &graph.0.nodes {
                if let Node::Clip(clip) = &entry.kind
                    && let super::loader::ClipLink::Direct(handle) = clip.clip
                {
                    crate::checkpoint::clip_targets(w, e, handle, out);
                }
            }
        }
        if let Some(runtime) = &self.runtime {
            for &handle in runtime.asset.clips.iter() {
                crate::checkpoint::clip_targets(w, e, handle, out);
            }
        }
    }
    fn capture_related_restore(w: &World, owners: &[Entity]) -> nara_app::FixedComponentRestore {
        let targets =
            crate::checkpoint::save_components::<crate::AnimationTargetEntities>(w, owners);
        let roots = crate::checkpoint::save_components::<RootMotion3d>(w, owners);
        let id = w.resource::<AnimationIds>().graph[SimClock::Fixed as usize];
        Box::new(move |world, phase, _| {
            targets(world, phase);
            roots(world, phase);
            if phase == nara_app::FixedRestorePhase::Write {
                world.resource_mut::<AnimationIds>().graph[SimClock::Fixed as usize] = id;
            }
            Ok(())
        })
    }
    fn encode_shared(w: &World, out: &mut nara_app::FixedBytes<'_>) {
        out.u64(w.resource::<AnimationIds>().graph[SimClock::Fixed as usize]);
    }
    fn encode(&self, w: &World, e: Entity, out: &mut nara_app::FixedBytes<'_>) {
        crate::checkpoint::encode_targets(w, e, out);
        out.option(w.get::<RootMotion3d>(e), |out, r| {
            out.tag(r.mode() as u8);
            out.option(r.root(), |out, id| out.bytes(id.as_uuid().as_bytes()));
            for x in r
                .delta()
                .translation
                .to_array()
                .into_iter()
                .chain(r.delta().rotation.to_array())
            {
                out.f32(x);
            }
        });
        crate::checkpoint::asset(w, self.graph, out);
        out.option(
            w.resource::<Assets<AnimationGraph>>().get(self.graph),
            |out, g| super::cooked::encode_runtime(self.graph, g, w, out),
        );
        out.flag(self.playing);
        out.flag(self.sampling);
        out.f32(self.marker_threshold);
        out.duration(self.hot_reload_blend_duration);
        out.option(self.error.as_ref(), |out, error| match error {
            AnimationGraphError::FailedClip(handle) => {
                out.tag(0);
                crate::checkpoint::clip(w, *handle, out);
            }
            e => {
                out.tag(1);
                out.text(&e.to_string());
            }
        });
        out.len_prefix(self.parameters.len());
        for (name, p) in &self.parameters {
            out.text(name);
            match p {
                AnimParam::Bool(v) => {
                    out.tag(0);
                    out.flag(*v);
                }
                AnimParam::Int(v) => {
                    out.tag(1);
                    out.u64(*v as u64);
                }
                AnimParam::Float(v) => {
                    out.tag(2);
                    out.f32(*v);
                }
                AnimParam::Trigger => out.tag(3),
            }
        }
        out.len_prefix(self.navigation.len());
        for (machine, request) in &self.navigation {
            out.len_prefix(machine.len());
            for segment in machine {
                out.text(segment);
            }
            out.text(&request.state);
            out.duration(request.duration);
        }
        let mut overlays: Vec<_> = self
            .marker_overlays
            .iter()
            .map(|(h, markers)| {
                out.entry_bytes(|entry| {
                    crate::checkpoint::clip(w, *h, entry);
                    for m in markers {
                        entry.duration(m.time);
                        entry.text(&m.name);
                    }
                })
            })
            .collect();
        overlays.sort_unstable();
        out.len_prefix(overlays.len());
        for entry in overlays {
            out.bytes(&entry);
        }
        self.bindings.encode(out);
        self.snapshot.encode(out);
        out.option(self.dead_blend.as_ref(), |out, d| d.encode(out));
        out.len_prefix(self.layer_only.len());
        for &i in &self.layer_only {
            out.len_prefix(i);
        }
        out.option(self.runtime.as_ref(), |out, r| {
            out.len_prefix(r.nodes.len());
            for node in &r.nodes {
                match node {
                    NodeState::New => out.tag(0),
                    NodeState::Clip {
                        handle,
                        play_id,
                        elapsed,
                        ..
                    } => {
                        out.tag(1);
                        crate::checkpoint::clip(w, *handle, out);
                        out.tag(play_id.0 as u8);
                        out.u64(play_id.1);
                        out.duration(*elapsed);
                    }
                    NodeState::Blend { cycles } => {
                        out.tag(2);
                        out.f64(*cycles);
                    }
                    NodeState::Blend2D {
                        cycles,
                        face,
                        hull_edge,
                    } => {
                        out.tag(3);
                        out.f64(*cycles);
                        out.option(*face, |o, x| o.len_prefix(x));
                        out.option(*hull_edge, |o, x| o.len_prefix(x));
                    }
                    NodeState::Machine(m) => {
                        out.tag(4);
                        out.len_prefix(m.current);
                        out.duration(m.age);
                        out.f64(m.cycles);
                        out.duration(m.fade.duration);
                        out.duration(m.fade.elapsed);
                        out.len_prefix(m.fade.sources.len());
                        for &(i, v) in &m.fade.sources {
                            out.len_prefix(i);
                            out.f64(v);
                        }
                    }
                }
            }
        });
    }
}
