use std::time::Duration;

use super::{Evaluation, Influence, Span};
use crate::graph::{
    AnimParam, AnimationGraphError, AnimationStateEventKind, BlendTimeSync, TransitionBlendMode,
    TransitionSource,
    definition::{Condition, Machine, Transition},
    loader::RuntimeNode as Node,
    playback::{EvalError, Fade, MachineState, NodeState},
    pose::{MotionBlend, Pose},
};

impl<'a> Evaluation<'a, '_> {
    pub(super) fn sample_machine(
        &mut self,
        slot: usize,
        machine: &'a Machine,
        span: Span,
    ) -> Result<Pose, EvalError> {
        let mut state = match std::mem::take(&mut self.scratch.nodes[slot]) {
            NodeState::Machine(state) => state,
            _ => {
                self.scratch.queue_state_events(
                    self.entity,
                    &machine.states[machine.initial],
                    AnimationStateEventKind::Enter,
                    span.start,
                );
                MachineState {
                    current: machine.initial,
                    ..MachineState::default()
                }
            }
        };
        let mut motion = None;
        let mut phase_cycles = 0.0;
        let mut remaining = span;
        let mut allow_immediate =
            !std::mem::replace(&mut self.scratch.visited_machines[slot], true);
        let mut requested = self.scratch.navigation.remove(&slot).and_then(
            |(id, to, duration, inertialize_halflife)| {
                self.scratch.resolved_requests.push(id);
                (to != state.current).then_some((
                    Duration::ZERO,
                    to,
                    duration,
                    inertialize_halflife,
                    &[][..],
                ))
            },
        );
        loop {
            let next = match requested.take() {
                Some(request) => Some(request),
                None => self
                    .transition(slot, machine, &state, remaining.len(), allow_immediate)?
                    .map(|(delay, rule)| {
                        (
                            delay,
                            rule.to,
                            rule.crossfade,
                            None,
                            rule.conditions.as_slice(),
                        )
                    }),
            };
            let Some((delay, to, mut crossfade, inertialize_halflife, conditions)) = next else {
                break;
            };
            let cut_halflife = inertialize_halflife.or_else(|| match self.transition_blend_mode {
                TransitionBlendMode::Inertialize { halflife_secs } if !crossfade.is_zero() => {
                    Some(halflife_secs)
                }
                _ => None,
            });
            if let Some(halflife) = cut_halflife {
                self.scratch.inertialize_cut = Some(halflife);
                crossfade = Duration::ZERO;
            }
            allow_immediate = false;
            if self.transitions_left == 0 {
                return Err(AnimationGraphError::TransitionLimit.into());
            }
            self.transitions_left -= 1;
            for condition in conditions {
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
                motion = self.scratch.motions.join(motion, prefix.motion)?;
                phase_cycles += prefix.phase_cycles;
                self.scratch.poses.recycle(prefix);
            }
            let destination = machine.states[to].node;
            let resume = if crossfade.is_zero() {
                for &(index, _) in &state.fade.sources {
                    if index != state.current {
                        self.scratch.deactivate_subtree(
                            self.data,
                            machine.states[index].node,
                            self.entity,
                            start,
                        );
                    }
                }
                state.fade.sources.clear();
                self.scratch.deactivate_subtree(
                    self.data,
                    machine.states[state.current].node,
                    self.entity,
                    start,
                );
                false
            } else {
                state.fade.interrupt(state.current);
                let active = |index| {
                    state
                        .fade
                        .sources
                        .iter()
                        .any(|&(source, _)| source == index)
                };
                if state.current != to && !active(state.current) {
                    self.scratch.deactivate_subtree(
                        self.data,
                        machine.states[state.current].node,
                        self.entity,
                        start,
                    );
                }
                active(to)
            };
            self.scratch.queue_state_events(
                self.entity,
                &machine.states[state.current],
                AnimationStateEventKind::Exit,
                start,
            );
            self.scratch.queue_state_events(
                self.entity,
                &machine.states[to],
                AnimationStateEventKind::Enter,
                start,
            );
            if !resume {
                let subtree = self.data.nodes[destination].start..=destination;
                self.scratch.nodes[subtree.clone()].fill(NodeState::New);
                self.scratch.visited_machines[subtree].fill(false);
            }
            state.current = to;
            state.age = Duration::ZERO;
            state.cycles = 0.0;
            state.fade.elapsed = Duration::ZERO;
            state.fade.duration = crossfade;
            remaining.start = start;
        }
        let mut pose = self.machine_pose(machine, &mut state, remaining)?;
        pose.motion = self.scratch.motions.join(motion, pose.motion)?;
        pose.phase_cycles += phase_cycles;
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
        let pose = if state.fade.duration.is_zero() {
            self.visit(machine.states[state.current].node, span)?
        } else {
            self.fade_pose(machine, state.current, &mut state.fade, span)?
        };
        state.cycles += pose.phase_cycles;
        Ok(pose)
    }

    fn fade_pose(
        &mut self,
        machine: &'a Machine,
        current: usize,
        fade: &mut Fade,
        span: Span,
    ) -> Result<Pose, EvalError> {
        let fade_end = span
            .start
            .saturating_add(fade.duration - fade.elapsed)
            .min(span.end);
        let shared = Span {
            end: fade_end,
            ..span
        };
        let mut motion = MotionBlend::new(self.scratch.masks.len());
        let mut phase_cycles = 0.0;
        let mut inputs = self.scratch.poses.take_inputs();
        let missing_destination =
            (!fade.sources.iter().any(|&(index, _)| index == current)).then_some((current, 0.0));
        for (index, from) in fade.sources.iter().copied().chain(missing_destination) {
            let influence = Influence::Crossfade {
                span_start: span.start,
                elapsed: fade.elapsed,
                duration: fade.duration,
                from,
                to: if index == current { 1.0 } else { 0.0 },
            };
            let mut pose = self.visit_influenced(machine.states[index].node, shared, influence)?;
            if index == current {
                phase_cycles = pose.phase_cycles;
            }
            let end_weight = influence.at(fade_end);
            // The sources move together during the shared interval. Compose only the
            // destination's remaining displacement, after it reaches full influence.
            motion.add(
                pose.motion.take(),
                (influence.at(span.start) + end_weight) * 0.5,
                &self.scratch.motions,
            );
            if end_weight > 0.0 && fade_end == span.end {
                inputs.push((end_weight, pose));
            } else {
                self.scratch.poses.recycle(pose);
            }
        }
        let motion = motion.finish(&mut self.scratch.motions)?;
        fade.elapsed += shared.len();
        if fade.elapsed == fade.duration {
            for &(index, _) in &fade.sources {
                if index != current {
                    self.scratch.deactivate_subtree(
                        self.data,
                        machine.states[index].node,
                        self.entity,
                        fade_end,
                    );
                }
            }
            fade.duration = Duration::ZERO;
            fade.sources.clear();
        }
        if fade_end < span.end {
            self.scratch.poses.recycle_inputs(inputs);
            let mut pose = self.visit(
                machine.states[current].node,
                Span {
                    start: fade_end,
                    ..span
                },
            )?;
            pose.motion = self.scratch.motions.join(motion, pose.motion)?;
            pose.phase_cycles += phase_cycles;
            return Ok(pose);
        }
        let pose = if inputs.len() == 1 {
            Ok(inputs.pop().unwrap().1)
        } else {
            let fields = self
                .bindings
                .with_pending(&self.scratch.pending_bindings)
                .with_world(self.world, None);
            self.scratch.poses.crossfade(&mut inputs, fields)
        };
        self.scratch.poses.recycle_inputs(inputs);
        let mut pose = pose?;
        pose.motion = motion;
        pose.phase_cycles = phase_cycles;
        Ok(pose)
    }

    fn transition(
        &mut self,
        slot: usize,
        machine: &'a Machine,
        state: &MachineState,
        step: Duration,
        allow_immediate: bool,
    ) -> Result<Option<(Duration, &'a Transition)>, EvalError> {
        let mut earliest = None;
        let mut duration = None;
        let state_node = self.clock_node(machine.states[state.current].node);
        let phase_clock = matches!(
            self.data.nodes[state_node].kind,
            Node::Blend1D {
                time_sync: BlendTimeSync::Phase,
                ..
            } | Node::Blend2D {
                time_sync: BlendTimeSync::Phase,
                ..
            }
        ) || self.slot_sync_group(state_node).is_some();
        for rule in &machine.transitions {
            let from_current = match rule.from {
                TransitionSource::Any => rule.to != state.current,
                TransitionSource::State(index) => index == state.current,
                TransitionSource::Alias(index) => {
                    machine.aliases[index].states.contains(&state.current)
                }
            };
            if !from_current
                || !rule
                    .conditions
                    .iter()
                    .all(|condition| self.matches(slot, condition))
            {
                continue;
            }
            let delay = match rule.exit_time {
                Some(time) if time > 0.0 && phase_clock && f64::from(time) <= state.cycles => {
                    Duration::ZERO
                }
                Some(time) if time > 0.0 => {
                    let period = match duration {
                        Some(duration) => duration,
                        None => {
                            // Once elected, the group period drives every follower's exit gate.
                            let group = self.slot_sync_group(state_node).map(|b| &b.group);
                            let period = group
                                .and_then(|name| self.scratch.sync_group_plans.get(name))
                                .filter(|_| !self.planning)
                                .map(|p| p.period)
                                .or_else(|| {
                                    group
                                        .and_then(|name| self.scratch.sync_groups.get(name))
                                        .map(|s| s.leader_period)
                                })
                                .filter(|p| !p.is_zero());
                            let resolved = if period.is_some() {
                                period
                            } else {
                                self.cycle_duration(state_node)?
                            };
                            *duration.insert(resolved)
                        }
                    };
                    let Some(period) = period else { continue };
                    let time = f64::from(time);
                    if phase_clock {
                        let Ok(delay) = Duration::try_from_secs_f64(
                            period.as_secs_f64() * (time - state.cycles),
                        ) else {
                            continue;
                        };
                        delay.max(Duration::from_nanos(1))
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
