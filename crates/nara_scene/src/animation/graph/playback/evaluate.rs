use std::time::Duration;

use bevy_ecs::{entity::Entity, world::World};
use nara_asset::{Assets, Handle};
use nara_core::Vec2;

use super::{
    AnimationGraphPlayer, EvalError, MachineState, NodeState, QueuedEvent, TickScratch, missing,
};
use crate::animation::{
    KeyframeValue, PropertyAnimationClip, PropertyPlaybackMode,
    graph::{
        AnimParam, AnimationEvent, AnimationGraphError, BlendTimeSync, BoneMask, ClipNode,
        LayerMode, RootMotionDelta,
        blend_space::weights_1d,
        definition::{Condition, GraphData, Machine, Node, Transition, Weight},
        pose::{Bindings, MotionBlend, Pose, RootChannel, Sample, root_channel, valid_motion},
        root_motion::RootMotionContext,
    },
    player::{MarkerBudget, sample_time, scan_markers, scene_target},
};

const TRANSITIONS_PER_TICK: usize = 1024;
const MARKER_EMISSIONS_PER_TICK: usize = 1024;
const MARKER_SCANS_PER_TICK: usize = 65_536;

#[derive(Clone, Copy)]
struct Span {
    start: Duration,
    end: Duration,
}

impl Span {
    fn len(self) -> Duration {
        self.end - self.start
    }
}

#[derive(Clone, Copy)]
struct SyncStep {
    before: f64,
    after: f64,
    period: Duration,
}

pub(super) struct ActiveMask {
    node: usize,
    root_weight: f32,
}

#[derive(Clone, Copy)]
pub(super) enum Influence {
    Constant(f64),
    Crossfade {
        span_start: Duration,
        elapsed: Duration,
        duration: Duration,
        from: f64,
        to: f64,
    },
}

impl Influence {
    fn at(self, time: Duration) -> f64 {
        match self {
            Self::Constant(weight) => weight,
            Self::Crossfade {
                span_start,
                elapsed,
                duration,
                from,
                to,
            } => {
                let elapsed = elapsed
                    .saturating_add(time.saturating_sub(span_start))
                    .min(duration);
                let progress = elapsed.as_secs_f64() / duration.as_secs_f64();
                from * (1.0 - progress) + to * progress
            }
        }
    }
}

pub(super) struct Evaluation<'a, 's> {
    world: &'a World,
    assets: &'a Assets<PropertyAnimationClip>,
    entity: Entity,
    data: &'a GraphData,
    root: Option<RootMotionContext>,
    marker_threshold: f64,
    bindings: &'a Bindings,
    scratch: &'s mut TickScratch,
    marker_budget: MarkerBudget,
    marker_order: usize,
    transitions_left: usize,
}

impl<'a, 's> Evaluation<'a, 's> {
    pub(super) fn new(
        world: &'a World,
        entity: Entity,
        player: &'a AnimationGraphPlayer,
        data: &'a GraphData,
        root: Option<RootMotionContext>,
        scratch: &'s mut TickScratch,
    ) -> Self {
        Self {
            world,
            assets: world.resource::<Assets<PropertyAnimationClip>>(),
            entity,
            data,
            root,
            marker_threshold: f64::from(player.marker_threshold),
            bindings: &player.bindings,
            scratch,
            // The bounded queue enforces the emission limit in chronological order.
            marker_budget: MarkerBudget::new(usize::MAX, MARKER_SCANS_PER_TICK),
            marker_order: 0,
            transitions_left: TRANSITIONS_PER_TICK,
        }
    }

    pub(super) fn evaluate(mut self, delta: Duration) -> Result<Pose, EvalError> {
        self.visit(
            self.data.root(),
            Span {
                start: Duration::ZERO,
                end: delta,
            },
        )
    }

    fn visit(&mut self, slot: usize, span: Span) -> Result<Pose, EvalError> {
        let node = &self.data.nodes[slot].kind;
        match node {
            Node::Clip(clip) => self.sample_clip(slot, *clip, span, None),
            Node::Blend1D { time_sync, .. } | Node::Blend2D { time_sync, .. } => {
                self.sample_blend(slot, self.blend_weights(node), *time_sync, span)
            }
            Node::Layer {
                base,
                layer,
                mask,
                mode,
                weight,
            } => {
                let weight = match *weight {
                    Weight::Constant(weight) => weight,
                    Weight::Parameter(index) => self.float(index).clamp(0.0, 1.0),
                };
                let weight = f64::from(weight);
                let mut base = if *mode == LayerMode::Override && mask.is_none() && weight > 0.0 {
                    self.visit_influenced(*base, span, Influence::Constant(1.0 - weight))?
                } else {
                    self.visit(*base, span)?
                };
                if weight == 0.0 {
                    return Ok(base);
                }
                if mask.is_some() {
                    self.scratch.masks.push(ActiveMask {
                        node: slot,
                        root_weight: 0.0,
                    });
                }
                let overlay = self.visit_influenced(*layer, span, Influence::Constant(weight));
                let root_weight = if mask.is_some() {
                    self.scratch
                        .masks
                        .pop()
                        .map_or(0.0, |mask| f64::from(mask.root_weight))
                } else {
                    1.0
                };
                let mut overlay = overlay?;
                base.layer(
                    &mut overlay,
                    *mode,
                    weight,
                    mask.as_ref(),
                    root_weight,
                    self.bindings.with_pending(&self.scratch.pending_bindings),
                )?;
                self.scratch.poses.recycle(overlay);
                Ok(base)
            }
            Node::Machine(machine) => self.sample_machine(slot, machine, span),
        }
    }

    fn sample_blend(
        &mut self,
        slot: usize,
        weights: [(usize, f64); 3],
        time_sync: BlendTimeSync,
        span: Span,
    ) -> Result<Pose, EvalError> {
        let sync = if time_sync == BlendTimeSync::Phase {
            if let Some(period) = self.weighted_period(&weights)? {
                let before = match self.scratch.nodes[slot] {
                    NodeState::Blend { cycles } => cycles,
                    _ => 0.0,
                };
                let after = before + span.len().as_secs_f64() / period.as_secs_f64();
                self.scratch.nodes[slot] = NodeState::Blend { cycles: after };
                Some(SyncStep {
                    before,
                    after,
                    period,
                })
            } else {
                None
            }
        } else {
            None
        };
        let mut active = weights
            .into_iter()
            .filter(|&(_, weight)| weight > 0.0)
            .peekable();
        let Some((child, weight)) = active.next() else {
            return Ok(self.scratch.poses.take());
        };
        let first = self.visit_blend_child(child, span, weight, sync)?;
        if active.peek().is_none() {
            return Ok(first);
        }
        let mut poses = [Some((weight, first)), None, None];
        for ((child, weight), pose) in active.zip(&mut poses[1..]) {
            *pose = Some((weight, self.visit_blend_child(child, span, weight, sync)?));
        }
        Ok(self
            .scratch
            .poses
            .blend(poses.into_iter().flatten(), |index| {
                self.bindings.field(&self.scratch.pending_bindings, index)
            })?)
    }

    fn visit_blend_child(
        &mut self,
        child: usize,
        span: Span,
        weight: f64,
        sync: Option<SyncStep>,
    ) -> Result<Pose, EvalError> {
        if let Some(sync) = sync {
            let Node::Clip(clip) = self.data.nodes[child].kind else {
                unreachable!("phase synchronization requires direct clips");
            };
            self.scratch.influences.push(Influence::Constant(weight));
            let pose = self.sample_clip(child, clip, span, Some(sync));
            self.scratch.influences.pop();
            pose
        } else {
            self.visit_influenced(child, span, Influence::Constant(weight))
        }
    }

    fn visit_influenced(
        &mut self,
        slot: usize,
        span: Span,
        influence: Influence,
    ) -> Result<Pose, EvalError> {
        self.scratch.influences.push(influence);
        let pose = self.visit(slot, span);
        self.scratch.influences.pop();
        pose
    }

    fn sample_clip(
        &mut self,
        slot: usize,
        node: ClipNode,
        span: Span,
        sync: Option<SyncStep>,
    ) -> Result<Pose, EvalError> {
        let clip = self.clip(node.clip)?;
        let revision = self.assets.slot_revision(node.clip);
        let previous = match &self.scratch.nodes[slot] {
            NodeState::Clip {
                elapsed,
                revision: previous,
            } if *previous == revision => Some(*elapsed),
            _ => None,
        };
        let mode = node.mode.unwrap_or(clip.mode());
        let (before, mut after, speed, first) = match sync {
            Some(sync) if node.speed > 0.0 => {
                let length = cycle_length(clip, mode);
                (
                    seconds(sync.before * length),
                    seconds(sync.after * length),
                    length / sync.period.as_secs_f64(),
                    previous.is_none() && sync.before == 0.0,
                )
            }
            _ => {
                let before = previous.unwrap_or_default();
                let speed = f64::from(node.speed);
                (
                    before,
                    before.saturating_add(seconds(span.len().as_secs_f64() * speed)),
                    speed,
                    previous.is_none(),
                )
            }
        };
        let mut before = before;
        if mode == PropertyPlaybackMode::Once {
            before = before.min(clip.duration());
            after = after.min(clip.duration());
        }
        let phase = sample_time(after, clip.duration(), mode);
        let mut pose = self.scratch.poses.take();
        let mut root_tracks = (None, None);
        for tracks in clip
            .tracks()
            .chunk_by(|a, b| a.target_child == b.target_child)
        {
            let authored = tracks[0].target_child;
            if self
                .scratch
                .masks
                .iter()
                .any(|mask| bone_mask(self.data, mask.node).weight(authored) == 0.0)
            {
                continue;
            }
            let target = match authored {
                Some(authored) => scene_target(self.world, self.entity, authored)?.1,
                None => self.entity,
            };
            for track in tracks {
                if self.root.as_ref().is_some_and(|root| root.root() == target)
                    && let Some(channel) = root_channel(track)?
                {
                    match channel {
                        RootChannel::Translation => root_tracks.0 = Some(track),
                        RootChannel::Rotation => root_tracks.1 = Some(track),
                    }
                } else {
                    let binding = self.bindings.bind(
                        &mut self.scratch.pending_bindings,
                        self.world,
                        target,
                        track,
                    );
                    pose.insert(binding, track, phase, node.mirror);
                }
            }
        }
        if let Some(root) = self.root
            && (root_tracks.0.is_some() || root_tracks.1.is_some())
        {
            // Authored aliases can reach the same physical root. Use the greatest participating
            // weight when its translation and rotation are addressed through different aliases.
            for scope in &mut self.scratch.masks {
                let mask = bone_mask(self.data, scope.node);
                for track in [root_tracks.0, root_tracks.1].into_iter().flatten() {
                    scope.root_weight = scope.root_weight.max(mask.weight(track.target_child));
                }
            }
            let motion = root
                .sample(
                    root_tracks,
                    clip.duration(),
                    mode,
                    before,
                    after,
                    node.mirror,
                )
                .ok_or(AnimationGraphError::NonFiniteSample)?;
            if let (Some(track), Some((value, reference))) =
                (root_tracks.0, motion.residual_translation)
            {
                let binding = self.bindings.bind(
                    &mut self.scratch.pending_bindings,
                    self.world,
                    root.root(),
                    track,
                );
                pose.fields.insert(
                    binding,
                    Sample::new(
                        KeyframeValue::Vec3(value),
                        KeyframeValue::Vec3(reference),
                        track.target_child,
                    ),
                );
            }
            if let (Some(track), Some((value, reference))) =
                (root_tracks.1, motion.residual_rotation)
            {
                let binding = self.bindings.bind(
                    &mut self.scratch.pending_bindings,
                    self.world,
                    root.root(),
                    track,
                );
                pose.fields.insert(
                    binding,
                    Sample::new(
                        KeyframeValue::Quat(value),
                        KeyframeValue::Quat(reference),
                        track.target_child,
                    ),
                );
            }
            pose.motion = Some(motion.delta);
        }
        self.scratch.nodes[slot] = NodeState::Clip {
            elapsed: after,
            revision,
        };
        let influences = &self.scratch.influences;
        let maximum: f64 = influences
            .iter()
            .map(|influence| influence.at(span.start).max(influence.at(span.end)))
            .product();
        if (first || before != after) && maximum > 0.0 && maximum >= self.marker_threshold {
            scan_markers(
                clip,
                mode,
                first,
                before,
                after,
                &mut self.marker_budget,
                |offset, marker| {
                    let local = if speed == 0.0 {
                        Duration::ZERO
                    } else {
                        seconds(offset.saturating_sub(before.as_nanos()) as f64 / (1e9 * speed))
                    };
                    let time = span.start.saturating_add(local).min(span.end);
                    let weight: f64 = influences
                        .iter()
                        .map(|influence| influence.at(time))
                        .product();
                    if weight > 0.0 && weight >= self.marker_threshold {
                        let order = (time, self.marker_order);
                        self.marker_order += 1;
                        let events = &mut self.scratch.events;
                        if events.len() == MARKER_EMISSIONS_PER_TICK {
                            if events.peek().is_some_and(|last| last.order <= order) {
                                return false;
                            }
                            events.pop();
                        }
                        events.push(QueuedEvent {
                            order,
                            event: AnimationEvent {
                                entity: self.entity,
                                clip: node.clip,
                                marker_name: marker.name.clone(),
                                time: marker.time,
                            },
                        });
                        true
                    } else {
                        false
                    }
                },
            );
        }
        Ok(pose)
    }

    fn clip(
        &self,
        handle: Handle<PropertyAnimationClip>,
    ) -> Result<&'a PropertyAnimationClip, EvalError> {
        self.assets.get(handle).ok_or_else(|| {
            missing(
                self.world,
                handle.id(),
                AnimationGraphError::FailedClip(handle),
            )
        })
    }

    fn sample_machine(
        &mut self,
        slot: usize,
        machine: &'a Machine,
        span: Span,
    ) -> Result<Pose, EvalError> {
        let mut state = match std::mem::take(&mut self.scratch.nodes[slot]) {
            NodeState::Machine(state) => state,
            _ => MachineState {
                current: machine.initial,
                ..MachineState::default()
            },
        };
        let mut motion = None;
        let mut remaining = span;
        let mut allow_immediate =
            !std::mem::replace(&mut self.scratch.visited_machines[slot], true);
        while let Some((delay, rule)) =
            self.transition(slot, machine, &state, remaining.len(), allow_immediate)?
        {
            allow_immediate = false;
            if self.transitions_left == 0 {
                return Err(AnimationGraphError::TransitionLimit.into());
            }
            self.transitions_left -= 1;
            for condition in &rule.conditions {
                if condition.value == AnimParam::Trigger {
                    self.scratch
                        .machine_triggers
                        .insert((slot, condition.parameter));
                    self.scratch.consumed[condition.parameter] = true;
                }
            }
            let start = remaining.start + delay;
            if !delay.is_zero() {
                let prefix = self.machine_pose(
                    machine,
                    &mut state,
                    Span {
                        end: start,
                        ..remaining
                    },
                )?;
                motion = join_motion(motion, prefix.motion)?;
                self.scratch.poses.recycle(prefix);
            }
            let destination = machine.states[rule.to].1;
            let resume = if rule.crossfade.is_zero() {
                state.fade.sources.clear();
                false
            } else {
                state.fade.interrupt(state.current);
                state
                    .fade
                    .sources
                    .iter()
                    .any(|&(index, _)| index == rule.to)
            };
            if !resume {
                let subtree = self.data.nodes[destination].start..=destination;
                self.scratch.nodes[subtree.clone()].fill(NodeState::New);
                self.scratch.visited_machines[subtree].fill(false);
            }
            state.current = rule.to;
            state.age = Duration::ZERO;
            state.fade.elapsed = Duration::ZERO;
            state.fade.duration = rule.crossfade;
            remaining.start = start;
        }
        let mut pose = self.machine_pose(machine, &mut state, remaining)?;
        pose.motion = join_motion(motion, pose.motion)?;
        self.scratch.nodes[slot] = NodeState::Machine(state);
        Ok(pose)
    }

    fn machine_pose(
        &mut self,
        machine: &'a Machine,
        state: &mut MachineState,
        span: Span,
    ) -> Result<Pose, EvalError> {
        state.age = state.age.saturating_add(span.len());
        let destination = machine.states[state.current].1;
        let fade = &mut state.fade;
        if fade.duration.is_zero() {
            return self.visit(destination, span);
        }
        let fade_end = span
            .start
            .saturating_add(fade.duration - fade.elapsed)
            .min(span.end);
        let shared = Span {
            end: fade_end,
            ..span
        };
        let mut motion = MotionBlend::default();
        let mut inputs = self.scratch.poses.take_inputs();
        let missing_destination = (!fade
            .sources
            .iter()
            .any(|&(index, _)| index == state.current))
        .then_some((state.current, 0.0));
        for (index, from) in fade.sources.iter().copied().chain(missing_destination) {
            let influence = Influence::Crossfade {
                span_start: span.start,
                elapsed: fade.elapsed,
                duration: fade.duration,
                from,
                to: if index == state.current { 1.0 } else { 0.0 },
            };
            let mut pose = self.visit_influenced(machine.states[index].1, shared, influence)?;
            let end_weight = influence.at(fade_end);
            // The sources move together during the shared interval. Compose only the
            // destination's remaining displacement, after it reaches full influence.
            motion.add(
                pose.motion.take(),
                (influence.at(span.start) + end_weight) * 0.5,
            );
            if end_weight > 0.0 && fade_end == span.end {
                inputs.push((end_weight, pose));
            } else {
                self.scratch.poses.recycle(pose);
            }
        }
        let motion = motion.finish()?;
        fade.elapsed += shared.len();
        if fade.elapsed == fade.duration {
            fade.duration = Duration::ZERO;
            fade.sources.clear();
        }
        if fade_end < span.end {
            self.scratch.poses.recycle_inputs(inputs);
            let mut pose = self.visit(
                destination,
                Span {
                    start: fade_end,
                    ..span
                },
            )?;
            pose.motion = join_motion(motion, pose.motion)?;
            return Ok(pose);
        }
        let mut pose = if inputs.len() == 1 {
            inputs.pop().unwrap().1
        } else {
            self.scratch.poses.crossfade(inputs.drain(..), |index| {
                self.bindings.field(&self.scratch.pending_bindings, index)
            })?
        };
        self.scratch.poses.recycle_inputs(inputs);
        pose.motion = motion;
        Ok(pose)
    }

    fn transition(
        &self,
        slot: usize,
        machine: &'a Machine,
        state: &MachineState,
        step: Duration,
        allow_immediate: bool,
    ) -> Result<Option<(Duration, &'a Transition)>, EvalError> {
        let mut earliest = None;
        let mut duration = None;
        let state_slot = machine.states[state.current].1;
        for rule in &machine.transitions {
            if (rule.to == state.current && rule.from != Some(state.current))
                || rule.from.is_some_and(|from| from != state.current)
                || !rule
                    .conditions
                    .iter()
                    .all(|condition| self.matches(slot, condition))
            {
                continue;
            }
            let delay = match rule.exit_time {
                Some(time) if time > 0.0 => {
                    let period = match duration {
                        Some(duration) => duration,
                        None => *duration.insert(self.cycle_duration(state_slot)?),
                    };
                    let Some(period) = period else { continue };
                    let time = f64::from(time);
                    if let Some(cycles) = self.synchronized_cycles(state_slot) {
                        let remaining = (time - cycles).max(0.0);
                        let Ok(delay) =
                            Duration::try_from_secs_f64(period.as_secs_f64() * remaining)
                        else {
                            continue;
                        };
                        if remaining == 0.0 {
                            Duration::ZERO
                        } else {
                            delay.max(Duration::from_nanos(1))
                        }
                    } else {
                        let Ok(exit) = Duration::try_from_secs_f64(period.as_secs_f64() * time)
                        else {
                            continue;
                        };
                        exit.max(Duration::from_nanos(1)).saturating_sub(state.age)
                    }
                }
                _ if allow_immediate => Duration::ZERO,
                _ => continue,
            };
            if delay <= step && earliest.is_none_or(|(previous, _)| delay < previous) {
                earliest = Some((delay, rule));
                if delay.is_zero() {
                    break;
                }
            }
        }
        Ok(earliest)
    }

    fn synchronized_cycles(&self, slot: usize) -> Option<f64> {
        match &self.data.nodes[slot].kind {
            Node::Blend1D {
                time_sync: BlendTimeSync::Phase,
                ..
            }
            | Node::Blend2D {
                time_sync: BlendTimeSync::Phase,
                ..
            } => Some(match self.scratch.nodes[slot] {
                NodeState::Blend { cycles } => cycles,
                _ => 0.0,
            }),
            Node::Layer { base, .. } => self.synchronized_cycles(*base),
            Node::Machine(machine) => {
                self.synchronized_cycles(self.current_state_slot(slot, machine))
            }
            _ => None,
        }
    }

    fn current_state_slot(&self, slot: usize, machine: &Machine) -> usize {
        let current = match &self.scratch.nodes[slot] {
            NodeState::Machine(state) => state.current,
            _ => machine.initial,
        };
        machine.states[current].1
    }

    fn cycle_duration(&self, slot: usize) -> Result<Option<Duration>, EvalError> {
        let node = &self.data.nodes[slot].kind;
        match node {
            Node::Clip(node) => {
                let clip = self.clip(node.clip)?;
                let length = cycle_length(clip, node.mode.unwrap_or(clip.mode()));
                Ok(Duration::try_from_secs_f64(length / f64::from(node.speed)).ok())
            }
            Node::Blend1D { time_sync, .. } | Node::Blend2D { time_sync, .. } => {
                let weights = self.blend_weights(node);
                if *time_sync == BlendTimeSync::Phase {
                    return self.weighted_period(&weights);
                }
                let mut duration = Duration::ZERO;
                for (child, weight) in weights {
                    if weight > 0.0 {
                        let Some(period) = self.cycle_duration(child)? else {
                            return Ok(None);
                        };
                        duration = duration.max(period);
                    }
                }
                Ok(Some(duration))
            }
            Node::Layer { base, .. } => self.cycle_duration(*base),
            Node::Machine(machine) => self.cycle_duration(self.current_state_slot(slot, machine)),
        }
    }

    fn weighted_period(&self, weights: &[(usize, f64); 3]) -> Result<Option<Duration>, EvalError> {
        let mut time = 0.0;
        let mut total = 0.0;
        for &(child, weight) in weights {
            if weight > 0.0
                && let Some(duration) = self.cycle_duration(child)?
                && !duration.is_zero()
            {
                time += duration.as_secs_f64() * weight;
                total += weight;
            }
        }
        Ok(Duration::try_from_secs_f64(time / total)
            .ok()
            .filter(|duration| !duration.is_zero()))
    }

    fn blend_weights(&self, node: &Node) -> [(usize, f64); 3] {
        match node {
            Node::Blend1D {
                parameter,
                positions,
                children,
                ..
            } => {
                let [left, right] = weights_1d(positions, self.float(*parameter))
                    .map(|(index, weight)| (children[index], weight));
                [left, right, (children[0], 0.0)]
            }
            Node::Blend2D {
                x,
                y,
                space,
                children,
                ..
            } => space
                .weights(Vec2::new(self.float(*x), self.float(*y)))
                .map(|(index, weight)| (children[index], weight)),
            _ => unreachable!("only blend nodes have blend weights"),
        }
    }

    fn float(&self, index: usize) -> f32 {
        let Some(AnimParam::Float(value)) = self.parameter(index) else {
            unreachable!("validated float parameter");
        };
        value
    }

    fn parameter(&self, index: usize) -> Option<AnimParam> {
        self.scratch.parameters[index].or_else(|| {
            let default = self.data.parameters[index].default;
            (default != AnimParam::Trigger).then_some(default)
        })
    }

    fn matches(&self, slot: usize, condition: &Condition) -> bool {
        match (self.parameter(condition.parameter), condition.value) {
            (Some(AnimParam::Bool(left)), AnimParam::Bool(right)) => left == right,
            (Some(AnimParam::Float(left)), AnimParam::Float(right)) => {
                condition.comparison.test(left, right)
            }
            (Some(AnimParam::Int(left)), AnimParam::Int(right)) => {
                condition.comparison.test(left, right)
            }
            (Some(AnimParam::Trigger), AnimParam::Trigger) => !self
                .scratch
                .machine_triggers
                .contains(&(slot, condition.parameter)),
            _ => false,
        }
    }
}

fn seconds(value: f64) -> Duration {
    Duration::try_from_secs_f64(value).unwrap_or(Duration::MAX)
}

fn bone_mask(graph: &GraphData, slot: usize) -> &BoneMask {
    let Node::Layer {
        mask: Some(mask), ..
    } = &graph.nodes[slot].kind
    else {
        unreachable!("an active mask belongs to a layer")
    };
    mask
}

fn cycle_length(clip: &PropertyAnimationClip, mode: PropertyPlaybackMode) -> f64 {
    let duration = clip.duration().as_secs_f64();
    if mode == PropertyPlaybackMode::PingPong {
        2.0 * duration
    } else {
        duration
    }
}

fn join_motion(
    a: Option<RootMotionDelta>,
    b: Option<RootMotionDelta>,
) -> Result<Option<RootMotionDelta>, AnimationGraphError> {
    match (a, b) {
        (Some(a), Some(b)) => valid_motion(a.then(b)).map(Some),
        _ => Ok(a.or(b)),
    }
}
