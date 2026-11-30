use std::{collections::BTreeMap, sync::Arc, time::Duration};

use bevy_ecs::{
    change_detection::DetectChangesMut,
    entity::Entity,
    prelude::{Component, Local, Messages, QueryState, With, World},
};
use nara_app::{FixedTime, VirtualTime};
use nara_asset::{AssetId, AssetSlotRevision, AssetStates, Assets, Handle, LoadState};

use super::{
    AnimParam, AnimationEvent, AnimationGraph, AnimationGraphError, RootMotion3d, RootMotionDelta,
    definition::Node,
};
use crate::animation::{
    AnimationClock, PropertyAnimationError,
    player::{CommitProperty, scene_target, stage_properties},
};

mod evaluate;

use evaluate::Evaluation;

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

    /// The committed state of a root state machine, including its crossfade destination.
    #[must_use]
    pub fn current_state(&self) -> Option<&str> {
        let runtime = self.runtime.as_ref()?;
        let graph = &runtime.graph.0;
        let Node::Machine(machine) = &graph.nodes[graph.root()].kind else {
            return None;
        };
        let NodeState::Machine(state) = &runtime.nodes[graph.root()] else {
            return None;
        };
        Some(machine.states[state.current].0.as_str())
    }

    /// Elapsed graph time in the current root state.
    #[must_use]
    pub fn state_elapsed(&self) -> Option<Duration> {
        let runtime = self.runtime.as_ref()?;
        match &runtime.nodes[runtime.graph.0.root()] {
            NodeState::Machine(state) => Some(state.age),
            _ => None,
        }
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

#[derive(Clone, Default)]
enum NodeState {
    #[default]
    New,
    Clip {
        elapsed: Duration,
        revision: AssetSlotRevision,
    },
    Machine(MachineState),
}

#[derive(Clone, Copy)]
struct MachineState {
    current: usize,
    age: Duration,
    fade: Option<Fade>,
}

#[derive(Clone, Copy)]
struct Fade {
    outgoing: usize,
    elapsed: Duration,
    duration: Duration,
}

pub(in crate::animation) type ActiveGraphs = QueryState<Entity, With<AnimationGraphPlayer>>;

#[derive(Default)]
pub(in crate::animation) struct TickScratch {
    entities: Vec<Entity>,
    nodes: Vec<NodeState>,
    parameters: Vec<Option<AnimParam>>,
    consumed: Vec<usize>,
    visited_machines: Vec<bool>,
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
        let Some(player) = world.get::<AnimationGraphPlayer>(entity) else {
            continue;
        };
        if player.clock != clock {
            continue;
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
        write(world);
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
    for &parameter in &scratch.consumed {
        player
            .parameters
            .remove(&tick.graph.0.parameters[parameter].name);
    }
    let runtime = player.runtime.get_or_insert_with(|| Playback {
        graph: tick.graph.clone(),
        nodes: Vec::new(),
    });
    runtime.graph = tick.graph;
    std::mem::swap(&mut runtime.nodes, &mut scratch.nodes);
    world
        .resource_mut::<Messages<AnimationEvent>>()
        .write_batch(tick.events);
    tick.motion
}

struct PreparedTick {
    graph: AnimationGraph,
    motion: RootMotionDelta,
    writes: Vec<CommitProperty>,
    events: Vec<AnimationEvent>,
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
    scratch.visited_machines.clear();
    scratch.visited_machines.resize(data.nodes.len(), false);
    for (name, &value) in &player.parameters {
        let index = data.parameter(name, value)?;
        scratch.parameters[index] = Some(value);
    }
    let root = match world.get::<RootMotion3d>(entity).map(RootMotion3d::root) {
        Some(Some(root)) => Some(scene_target(world, entity, root)?.1),
        Some(None) => Some(entity),
        None => None,
    };

    let (pose, events) =
        Evaluation::new(world, entity, data, player.marker_threshold, root, scratch)
            .evaluate(delta)?;
    let motion = pose.motion.unwrap_or_default();
    let writes = stage_properties(world, pose.properties(), |_, target| Ok(Some(target)))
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
        events,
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
