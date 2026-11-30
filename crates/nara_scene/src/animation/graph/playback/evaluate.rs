use std::time::Duration;

use bevy_ecs::{entity::Entity, world::World};
use nara_asset::{Assets, Handle};
use nara_core::Vec2;

use super::{EvalError, Fade, MachineState, NodeState, TickScratch, missing};
use crate::animation::{
    PropertyAnimationClip, PropertyPlaybackMode,
    graph::{
        AnimParam, AnimationEvent, AnimationGraphError, BoneMask, ClipNode, RootMotionDelta,
        blend_space::weights_1d,
        definition::{Condition, GraphData, Machine, Node, Transition, Weight},
        pose::{Pose, RootChannel, mix_motion, root_channel, valid_motion},
        root_motion::{mirror_rotation, sample_delta},
    },
    player::{sample_time, scene_target, visit_markers},
};

const TRANSITIONS_PER_TICK: usize = 1024;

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
enum Influence {
    Constant(f64),
    Crossfade {
        span_start: Duration,
        fade: Fade,
        incoming: bool,
    },
}

impl Influence {
    fn at(self, time: Duration) -> f64 {
        match self {
            Self::Constant(weight) => weight,
            Self::Crossfade {
                span_start,
                fade,
                incoming,
            } => {
                let elapsed = fade
                    .elapsed
                    .saturating_add(time.saturating_sub(span_start))
                    .min(fade.duration);
                if incoming {
                    elapsed.as_secs_f64() / fade.duration.as_secs_f64()
                } else {
                    (fade.duration - elapsed).as_secs_f64() / fade.duration.as_secs_f64()
                }
            }
        }
    }
}

pub(super) struct Evaluation<'a, 's> {
    world: &'a World,
    assets: &'a Assets<PropertyAnimationClip>,
    entity: Entity,
    data: &'a GraphData,
    root: Option<Entity>,
    marker_threshold: f64,
    scratch: &'s mut TickScratch,
    masks: Vec<&'a BoneMask>,
    influences: Vec<Influence>,
    events: Vec<(Duration, AnimationEvent)>,
    transitions_left: usize,
}

impl<'a, 's> Evaluation<'a, 's> {
    pub(super) fn new(
        world: &'a World,
        entity: Entity,
        data: &'a GraphData,
        marker_threshold: f32,
        root: Option<Entity>,
        scratch: &'s mut TickScratch,
    ) -> Self {
        Self {
            world,
            assets: world.resource::<Assets<PropertyAnimationClip>>(),
            entity,
            data,
            root,
            marker_threshold: f64::from(marker_threshold),
            scratch,
            masks: Vec::new(),
            influences: Vec::new(),
            events: Vec::new(),
            transitions_left: TRANSITIONS_PER_TICK,
        }
    }

    pub(super) fn evaluate(
        mut self,
        delta: Duration,
    ) -> Result<(Pose<'a>, Vec<AnimationEvent>), EvalError> {
        let pose = self.visit(
            self.data.root(),
            Span {
                start: Duration::ZERO,
                end: delta,
            },
        )?;
        self.events.sort_by_key(|(time, _)| *time);
        Ok((
            pose,
            self.events.into_iter().map(|(_, event)| event).collect(),
        ))
    }

    fn visit(&mut self, slot: usize, span: Span) -> Result<Pose<'a>, EvalError> {
        let node = &self.data.nodes[slot].kind;
        match node {
            Node::Clip(clip) => self.sample_clip(slot, *clip, span),
            Node::Blend1D { .. } | Node::Blend2D { .. } => {
                let weights = self.blend_weights(node);
                let mut active = weights
                    .into_iter()
                    .filter(|&(_, weight)| weight > 0.0)
                    .peekable();
                let Some((first, weight)) = active.next() else {
                    return Ok(Pose::default());
                };
                let first_pose =
                    self.visit_influenced(first, span, Influence::Constant(weight), None)?;
                if active.peek().is_none() {
                    return Ok(first_pose);
                }
                let mut poses = [Some((weight, first_pose)), None, None];
                for ((child, weight), pose) in active.zip(&mut poses[1..]) {
                    *pose = Some((
                        weight,
                        self.visit_influenced(child, span, Influence::Constant(weight), None)?,
                    ));
                }
                Ok(Pose::blend(poses.into_iter().flatten())?)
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
                let base = self.visit(*base, span)?;
                if weight == 0.0 {
                    return Ok(base);
                }
                let weight = f64::from(weight);
                let overlay = self.visit_influenced(
                    *layer,
                    span,
                    Influence::Constant(weight),
                    mask.as_ref(),
                )?;
                Ok(base.layer(overlay, *mode, weight)?)
            }
            Node::Machine(machine) => self.sample_machine(slot, machine, span),
        }
    }

    fn visit_influenced(
        &mut self,
        slot: usize,
        span: Span,
        influence: Influence,
        mask: Option<&'a BoneMask>,
    ) -> Result<Pose<'a>, EvalError> {
        self.influences.push(influence);
        if let Some(mask) = mask {
            self.masks.push(mask);
        }
        let pose = self.visit(slot, span);
        self.influences.pop();
        if mask.is_some() {
            self.masks.pop();
        }
        pose
    }

    fn sample_clip(
        &mut self,
        slot: usize,
        node: ClipNode,
        span: Span,
    ) -> Result<Pose<'a>, EvalError> {
        let clip = self.clip(node.clip)?;
        let revision = self.assets.slot_revision(node.clip);
        let previous = match &self.scratch.nodes[slot] {
            NodeState::Clip {
                elapsed,
                revision: previous,
            } if *previous == revision => Some(*elapsed),
            _ => None,
        };
        let before = previous.unwrap_or_default();
        let speed = f64::from(node.speed);
        let mut after = before.saturating_add(seconds(span.len().as_secs_f64() * speed));
        let mode = node.mode.unwrap_or(clip.mode());
        if mode == PropertyPlaybackMode::Once {
            after = after.min(clip.duration());
        }
        let phase = sample_time(after, clip.duration(), mode);
        let mut pose = Pose::default();
        let mut root_tracks = (None, None);
        for tracks in clip
            .tracks()
            .chunk_by(|a, b| a.target_child == b.target_child)
        {
            let authored = tracks[0].target_child;
            if !self.masks.iter().all(|mask| mask.contains(authored)) {
                continue;
            }
            let target = match authored {
                Some(authored) => scene_target(self.world, self.entity, authored)?.1,
                None => self.entity,
            };
            for track in tracks {
                if self.root == Some(target)
                    && let Some(channel) = root_channel(track)?
                {
                    match channel {
                        RootChannel::Translation => root_tracks.0 = Some(track),
                        RootChannel::Rotation => root_tracks.1 = Some(track),
                    }
                } else {
                    pose.insert(target, track, phase, node.mirror);
                }
            }
        }
        if root_tracks.0.is_some() || root_tracks.1.is_some() {
            let mut motion = sample_delta(root_tracks, clip.duration(), mode, before, after)
                .ok_or(AnimationGraphError::NonFiniteSample)?;
            if node.mirror {
                motion.translation.x = -motion.translation.x;
                motion.rotation = mirror_rotation(motion.rotation);
            }
            pose.motion = Some(motion);
        }
        self.scratch.nodes[slot] = NodeState::Clip {
            elapsed: after,
            revision,
        };
        if previous.is_none() || before != after {
            visit_markers(
                clip,
                mode,
                previous.is_none(),
                before,
                after,
                |offset, marker| {
                    let local = if speed == 0.0 {
                        Duration::ZERO
                    } else {
                        seconds((offset - before.as_nanos()) as f64 / (1e9 * speed))
                    };
                    let time = span.start.saturating_add(local).min(span.end);
                    let weight: f64 = self
                        .influences
                        .iter()
                        .map(|influence| influence.at(time))
                        .product();
                    if weight > 0.0 && weight >= self.marker_threshold {
                        self.events.push((
                            time,
                            AnimationEvent {
                                entity: self.entity,
                                clip: node.clip,
                                marker_name: marker.name.clone(),
                                time: marker.time,
                            },
                        ));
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
    ) -> Result<Pose<'a>, EvalError> {
        let mut state = self.machine_state(slot, machine);
        let mut motion = None;
        let mut remaining = span;
        let mut allow_immediate =
            !std::mem::replace(&mut self.scratch.visited_machines[slot], true);
        while let Some((delay, rule)) =
            self.transition(machine, state, remaining.len(), allow_immediate)?
        {
            allow_immediate = false;
            if self.transitions_left == 0 {
                return Err(AnimationGraphError::TransitionLimit.into());
            }
            self.transitions_left -= 1;
            for condition in &rule.conditions {
                if condition.value == AnimParam::Trigger
                    && self.scratch.parameters[condition.parameter]
                        .take()
                        .is_some()
                {
                    self.scratch.consumed.push(condition.parameter);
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
            }
            let destination = machine.states[rule.to].1;
            for node in &mut self.scratch.nodes[self.data.nodes[destination].start..=destination] {
                *node = NodeState::New;
            }
            state = MachineState {
                current: rule.to,
                age: Duration::ZERO,
                fade: (!rule.crossfade.is_zero()).then_some(Fade {
                    outgoing: state.current,
                    elapsed: Duration::ZERO,
                    duration: rule.crossfade,
                }),
            };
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
    ) -> Result<Pose<'a>, EvalError> {
        state.age = state.age.saturating_add(span.len());
        let destination = machine.states[state.current].1;
        let Some(mut fade) = state.fade else {
            return self.visit(destination, span);
        };
        let fade_end = span
            .start
            .saturating_add(fade.duration - fade.elapsed)
            .min(span.end);
        let outgoing = Influence::Crossfade {
            span_start: span.start,
            fade,
            incoming: false,
        };
        let incoming = Influence::Crossfade {
            span_start: span.start,
            fade,
            incoming: true,
        };
        let shared = Span {
            end: fade_end,
            ..span
        };
        let mut from =
            self.visit_influenced(machine.states[fade.outgoing].1, shared, outgoing, None)?;
        let mut to = self.visit_influenced(destination, shared, incoming, None)?;
        let end_weight = incoming.at(fade_end);
        // Blend concurrent displacements in the same starting frame. Compose only when
        // the destination advances past the shared interval on its own.
        let motion = blend_motion(
            from.motion.take(),
            to.motion.take(),
            (incoming.at(span.start) + end_weight) * 0.5,
        )?;
        fade.elapsed += shared.len();
        state.fade = (fade.elapsed < fade.duration).then_some(fade);
        if fade_end < span.end {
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
        let mut pose = if state.fade.is_none() {
            to
        } else {
            Pose::blend([(outgoing.at(fade_end), from), (end_weight, to)])?
        };
        pose.motion = motion;
        Ok(pose)
    }

    fn machine_state(&self, slot: usize, machine: &Machine) -> MachineState {
        match self.scratch.nodes[slot] {
            NodeState::Machine(state) => state,
            _ => MachineState {
                current: machine.initial,
                age: Duration::ZERO,
                fade: None,
            },
        }
    }

    fn transition(
        &self,
        machine: &'a Machine,
        state: MachineState,
        step: Duration,
        allow_immediate: bool,
    ) -> Result<Option<(Duration, &'a Transition)>, EvalError> {
        let mut earliest = None;
        let mut duration = None;
        for rule in &machine.transitions {
            if rule.to == state.current
                || rule.from.is_some_and(|from| from != state.current)
                || !rule
                    .conditions
                    .iter()
                    .all(|condition| self.matches(condition))
            {
                continue;
            }
            let delay = match rule.exit_time {
                Some(time) if time > 0.0 => {
                    let duration = match duration {
                        Some(duration) => duration,
                        None => {
                            *duration.insert(self.cycle_duration(machine.states[state.current].1)?)
                        }
                    };
                    seconds(duration.as_secs_f64() * f64::from(time))
                        .max(Duration::from_nanos(1))
                        .saturating_sub(state.age)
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

    fn cycle_duration(&self, slot: usize) -> Result<Duration, EvalError> {
        let node = &self.data.nodes[slot].kind;
        match node {
            Node::Clip(node) => {
                let clip = self.clip(node.clip)?;
                let traversals =
                    if node.mode.unwrap_or(clip.mode()) == PropertyPlaybackMode::PingPong {
                        2.0
                    } else {
                        1.0
                    };
                Ok(seconds(
                    clip.duration().as_secs_f64() * traversals / f64::from(node.speed),
                ))
            }
            Node::Blend1D { .. } | Node::Blend2D { .. } => {
                let mut duration = Duration::ZERO;
                for (child, weight) in self.blend_weights(node) {
                    if weight > 0.0 {
                        duration = duration.max(self.cycle_duration(child)?);
                    }
                }
                Ok(duration)
            }
            Node::Layer { base, .. } => self.cycle_duration(*base),
            Node::Machine(machine) => {
                self.cycle_duration(machine.states[self.machine_state(slot, machine).current].1)
            }
        }
    }

    fn blend_weights(&self, node: &Node) -> [(usize, f64); 3] {
        match node {
            Node::Blend1D {
                parameter,
                positions,
                children,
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

    fn matches(&self, condition: &Condition) -> bool {
        match (self.parameter(condition.parameter), condition.value) {
            (Some(AnimParam::Bool(left)), AnimParam::Bool(right)) => left == right,
            (Some(AnimParam::Float(left)), AnimParam::Float(right)) => {
                condition.comparison.test(left, right)
            }
            (Some(AnimParam::Int(left)), AnimParam::Int(right)) => {
                condition.comparison.test(left, right)
            }
            (Some(AnimParam::Trigger), AnimParam::Trigger) => true,
            _ => false,
        }
    }
}

fn seconds(value: f64) -> Duration {
    Duration::try_from_secs_f64(value).unwrap_or(Duration::MAX)
}

fn blend_motion(
    outgoing: Option<RootMotionDelta>,
    incoming: Option<RootMotionDelta>,
    incoming_weight: f64,
) -> Result<Option<RootMotionDelta>, AnimationGraphError> {
    if outgoing.is_none() && incoming.is_none() {
        return Ok(None);
    }
    valid_motion(mix_motion(
        outgoing.unwrap_or_default(),
        incoming.unwrap_or_default(),
        incoming_weight,
    ))
    .map(Some)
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
