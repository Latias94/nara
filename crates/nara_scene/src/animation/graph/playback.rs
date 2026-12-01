use std::{
    borrow::Cow,
    cmp::Ordering,
    collections::{BTreeMap, BinaryHeap, HashSet},
    sync::Arc,
    time::Duration,
};

use bevy_ecs::{
    change_detection::DetectChangesMut,
    entity::Entity,
    prelude::{Component, Local, Messages, QueryState, With, World},
};
use nara_app::{FixedTime, VirtualTime};
use nara_asset::{AssetId, AssetSlotRevision, AssetStates, Assets, Handle, LoadState};
use nara_reflect::Schema;

use super::{
    AnimParam, AnimationEvent, AnimationGraph, AnimationGraphError, RootMotion3d, RootMotionDelta,
    definition::Node,
    pose::{Bindings, Motion, MotionScratch, PoseScratch, Sample},
    root_motion::{RootMotionContext, preserve_owner_plane},
};
use crate::{
    animation::{
        AnimationClock, PropertyAnimationError,
        player::{
            CommitProperty, PropertySample, read_rest_property, scene_target, stage_properties,
        },
    },
    spatial::Transform3d,
};

mod evaluate;
#[cfg(test)]
mod tests;

use evaluate::{Evaluation, Influence};

/// Advances an independent instance of a shared animation graph.
/// On the same entity, this player owns sampling while a property player is suspended.
#[derive(Component)]
pub struct AnimationGraphPlayer {
    graph: Handle<AnimationGraph>,
    pub clock: AnimationClock,
    parameters: BTreeMap<String, AnimParam>,
    marker_threshold: f32,
    playing: bool,
    sampling: bool,
    runtime: Option<Playback>,
    bindings: Bindings,
    layer_only: Vec<usize>,
    error: Option<AnimationGraphError>,
}

impl AnimationGraphPlayer {
    #[must_use]
    pub const fn new(graph: Handle<AnimationGraph>) -> Self {
        Self {
            graph,
            clock: AnimationClock::Fixed,
            parameters: BTreeMap::new(),
            marker_threshold: 0.5,
            playing: true,
            sampling: false,
            runtime: None,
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
            runtime.graph.0.parameter(name, value)?;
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

    /// Sets the minimum positive clip influence at the moment a crossed marker is emitted.
    pub fn set_marker_threshold(&mut self, weight: f32) -> Result<(), AnimationGraphError> {
        if !(0.0..=1.0).contains(&weight) {
            return Err(AnimationGraphError::InvalidMarkerThreshold);
        }
        self.marker_threshold = weight;
        Ok(())
    }

    /// The committed state of the root state machine, including its crossfade destination.
    /// Layer nodes expose the state machine of their base input.
    #[must_use]
    pub fn current_state(&self) -> Option<&str> {
        let runtime = self.runtime.as_ref()?;
        let graph = &runtime.graph.0;
        let slot = runtime.base_slot();
        let Node::Machine(machine) = &graph.nodes[slot].kind else {
            return None;
        };
        let NodeState::Machine(state) = &runtime.nodes[slot] else {
            return None;
        };
        Some(machine.states[state.current].0.as_str())
    }

    /// Elapsed graph time in the current state reported by [`Self::current_state`].
    #[must_use]
    pub fn state_elapsed(&self) -> Option<Duration> {
        let runtime = self.runtime.as_ref()?;
        match &runtime.nodes[runtime.base_slot()] {
            NodeState::Machine(state) => Some(state.age),
            _ => None,
        }
    }

    /// Reads the active value for a resident graph parameter. An unarmed trigger returns `None`.
    #[must_use]
    pub fn parameter(&self, name: &str) -> Option<AnimParam> {
        if let Some(value) = self.parameters.get(name) {
            return Some(*value);
        }
        let parameters = &self.runtime.as_ref()?.graph.0.parameters;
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

struct Playback {
    graph: AnimationGraph,
    nodes: Vec<NodeState>,
}

impl Playback {
    fn base_slot(&self) -> usize {
        let graph = &self.graph.0;
        let mut slot = graph.root();
        while let Node::Layer { base, .. } = graph.nodes[slot].kind {
            slot = base;
        }
        slot
    }
}

#[derive(Default)]
enum NodeState {
    #[default]
    New,
    Clip {
        elapsed: Duration,
        revision: AssetSlotRevision,
    },
    Blend {
        cycles: f64,
    },
    Machine(MachineState),
}

impl Clone for NodeState {
    fn clone(&self) -> Self {
        match self {
            Self::New => Self::New,
            Self::Clip { elapsed, revision } => Self::Clip {
                elapsed: *elapsed,
                revision: revision.clone(),
            },
            Self::Blend { cycles } => Self::Blend { cycles: *cycles },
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

pub(in crate::animation) type ActiveGraphs = QueryState<Entity, With<AnimationGraphPlayer>>;

#[derive(Default)]
pub(in crate::animation) struct TickScratch {
    entities: Vec<Entity>,
    nodes: Vec<NodeState>,
    parameters: Vec<Option<AnimParam>>,
    consumed: Vec<bool>,
    machine_triggers: HashSet<(usize, usize)>,
    visited_machines: Vec<bool>,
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
    events: BinaryHeap<QueuedEvent>,
    ordered_events: Vec<AnimationEvent>,
}

struct QueuedEvent {
    order: (Duration, usize),
    event: AnimationEvent,
}

impl PartialEq for QueuedEvent {
    fn eq(&self, other: &Self) -> bool {
        self.order == other.order
    }
}

impl Eq for QueuedEvent {}

impl PartialOrd for QueuedEvent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueuedEvent {
    fn cmp(&self, other: &Self) -> Ordering {
        self.order.cmp(&other.order)
    }
}

pub(in crate::animation) fn advance_fixed(
    world: &mut World,
    query: &mut ActiveGraphs,
    scratch: Local<TickScratch>,
) {
    let delta = world.resource::<FixedTime>().delta();
    advance(world, query, scratch, AnimationClock::Fixed, delta);
}

pub(in crate::animation) fn advance_virtual(
    world: &mut World,
    query: &mut ActiveGraphs,
    scratch: Local<TickScratch>,
) {
    let delta = world.resource::<VirtualTime>().delta;
    advance(world, query, scratch, AnimationClock::Virtual, delta);
}

fn advance(
    world: &mut World,
    query: &mut ActiveGraphs,
    mut scratch: Local<TickScratch>,
    clock: AnimationClock,
    delta: Duration,
) {
    let scratch = &mut *scratch;
    scratch.entities.clear();
    scratch.entities.extend(query.iter(world));
    for index in 0..scratch.entities.len() {
        let entity = scratch.entities[index];
        let Some(mut player) = world.get::<AnimationGraphPlayer>(entity) else {
            continue;
        };
        if player.clock != clock {
            continue;
        }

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
            let Some(current) = world.get::<AnimationGraphPlayer>(entity) else {
                continue;
            };
            player = current;
        }

        let mut motion = RootMotionDelta::IDENTITY;
        if player.playing {
            match prepare(world, entity, player, scratch, delta) {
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
        if let Some(mut root) = world.get_mut::<RootMotion3d>(entity)
            && root.delta() != motion
        {
            root.set_delta(motion);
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
    for write in tick.writes {
        write.commit(world);
    }
    // A component hook can restart, replace, or remove the player during a prepared write.
    let Some(mut player) = world.get_mut::<AnimationGraphPlayer>(entity) else {
        return RootMotionDelta::IDENTITY;
    };
    if !player.sampling {
        return RootMotionDelta::IDENTITY;
    }
    player.sampling = false;
    player.error = None;
    for (parameter, &consumed) in tick.graph.0.parameters.iter().zip(&scratch.consumed) {
        if consumed {
            player.parameters.remove(&parameter.name);
        }
    }
    player.bindings.commit(&mut scratch.pending_bindings);
    std::mem::swap(&mut player.layer_only, &mut scratch.layer_only);
    let runtime = player.runtime.get_or_insert_with(|| Playback {
        graph: tick.graph.clone(),
        nodes: Vec::new(),
    });
    runtime.graph = tick.graph;
    std::mem::swap(&mut runtime.nodes, &mut scratch.nodes);
    while let Some(queued) = scratch.events.pop() {
        scratch.ordered_events.push(queued.event);
    }
    world
        .resource_mut::<Messages<AnimationEvent>>()
        .write_batch(scratch.ordered_events.drain(..).rev());
    tick.motion
}

struct PreparedTick {
    graph: AnimationGraph,
    motion: RootMotionDelta,
    writes: Vec<CommitProperty>,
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

fn prepare(
    world: &World,
    entity: Entity,
    player: &AnimationGraphPlayer,
    scratch: &mut TickScratch,
    delta: Duration,
) -> Result<PreparedTick, EvalError> {
    let graph = world
        .resource::<Assets<AnimationGraph>>()
        .get(player.graph)
        .ok_or_else(|| missing(world, player.graph.id(), AnimationGraphError::FailedGraph))?;
    let data = &graph.0;
    if let Some(runtime) = &player.runtime
        && Arc::ptr_eq(&runtime.graph.0, data)
    {
        scratch.nodes.clone_from(&runtime.nodes);
    } else {
        scratch.nodes.clear();
        scratch.nodes.resize(data.nodes.len(), NodeState::New);
    }

    scratch.parameters.clear();
    scratch.parameters.resize(data.parameters.len(), None);
    scratch.consumed.clear();
    scratch.consumed.resize(data.parameters.len(), false);
    scratch.machine_triggers.clear();
    scratch.visited_machines.clear();
    scratch.visited_machines.resize(data.nodes.len(), false);
    scratch.motions.clear();
    scratch.masks.clear();
    scratch.influences.clear();
    scratch.events.clear();
    for (name, &value) in &player.parameters {
        let index = data.parameter(name, value)?;
        scratch.parameters[index] = Some(value);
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

    let mut pose = Evaluation::new(world, entity, player, data, root, scratch).evaluate(delta)?;
    let motion = pose
        .motion
        .map_or_else(RootMotionDelta::default, Motion::delta);
    let fields = player.bindings.with_pending(&scratch.pending_bindings);
    let binding = |index| player.bindings.field(&scratch.pending_bindings, index);
    scratch.restoring.clear();
    for &index in &player.layer_only {
        let field = binding(index);
        if pose.covers(index, fields) {
            continue;
        }
        let rest = field.rest()?;
        if read_rest_property(world, field.target, &field.component, &field.path, rest).is_ok() {
            pose.fields
                .insert(index, Sample::new(rest.clone(), rest.clone(), None));
            scratch.restoring.push(index);
        }
    }
    if root.is_some_and(|root| root.keeps_owner_plane())
        && let Some(owner) = world.get::<Transform3d>(entity)
    {
        for (&index, sample) in &mut pose.fields {
            let field = binding(index);
            if field.target == entity && field.component.as_str() == Transform3d::COMPONENT_ID {
                preserve_owner_plane(owner, &field.path, &mut sample.value);
            }
        }
    }
    scratch.layer_only.clear();
    scratch.field_order.clear();
    scratch.field_order.extend(pose.fields.keys().copied());
    scratch
        .field_order
        .sort_unstable_by(|&a, &b| binding(a).key().cmp(&binding(b).key()));
    let samples = scratch.field_order.iter().map(|&index| {
        let field = binding(index);
        let sample = &pose.fields[&index];
        PropertySample {
            target: index,
            component: &field.component,
            path: &field.path,
            value: Cow::Borrowed(&sample.value),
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
        |_, index| Ok(Some(binding(index).target)),
        |index| {
            if scratch.restoring.contains(&index) {
                // An inactive layer can restore after hydration while the base keeps playing.
                scratch.layer_only.push(index);
                true
            } else {
                false
            }
        },
    );
    scratch.poses.recycle(pose);
    let writes = writes
        .map_err(|error| match error {
            PropertyAnimationError::UnpreparedBlendApplier(component) => {
                AnimationGraphError::CustomPropertyWriter(component)
            }
            error => error.into(),
        })?
        .ok_or(EvalError::Pending)?;
    Ok(PreparedTick {
        graph: graph.clone(),
        motion,
        writes,
    })
}

fn missing(world: &World, id: AssetId, failed: AnimationGraphError) -> EvalError {
    if world
        .resource::<AssetStates>()
        .state(id)
        .is_some_and(|state| matches!(state.load_state(), LoadState::Failed { .. }))
    {
        EvalError::Failed(failed)
    } else {
        EvalError::Pending
    }
}
