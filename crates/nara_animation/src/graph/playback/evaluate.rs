use std::{ops::ControlFlow, time::Duration};

use nara_app::SimClock;
use nara_asset::{AssetStates, Assets, Handle, LoadState};
use nara_core::Vec2;
use nara_ecs::{Entity, World};

use super::{
    ActiveNotifyWindow, AnimationGraphPlayer, EvalError, NodeState, NotifyWindowKey, QueuedEvent,
    ResolvedGraph, TickScratch, notify_normalized_time,
};
use crate::{
    KeyframeValue, PropertyAnimationClip, PropertyMarker, PropertyPlaybackMode,
    graph::{
        AnimNotifyStateEvent, AnimNotifyStatePhase, AnimNotifyStateWindow, AnimParam,
        AnimationEvent, AnimationGraphError, AnimationPlayId, BlendTimeSync, BoneMask, ClipNode,
        LayerMode, SyncGroupBinding, SyncGroupRole, TransitionBlendMode,
        blend_space::weights_1d,
        definition::Weight,
        loader::{ClipLink, RuntimeGraph, RuntimeNode as Node},
        pose::{Bindings, MotionBlend, Pose, RootChannel, Sample, root_channel},
        root_motion::RootMotionContext,
    },
    player::{MarkerBudget, MarkerTracks, sample_time, scan_markers, scene_target},
};

mod clock;
mod machine;

use clock::finite_period;

const TRANSITIONS_PER_TICK: usize = 1024;
const MARKER_EMISSIONS_PER_TICK: usize = 1024;
const MARKER_SCANS_PER_TICK: usize = 65_536;

#[derive(Clone, Copy)]
pub(super) struct Span {
    start: Duration,
    end: Duration,
}

impl Span {
    fn len(self) -> Duration {
        self.end - self.start
    }
}

#[derive(Clone, Copy)]
pub(super) struct SyncStep {
    pub(super) before: f64,
    pub(super) after: f64,
    pub(super) period: Duration,
}

#[derive(Clone, Copy)]
struct Participant {
    span: Span,
    period: Duration,
    priority: u8,
    weight: f64,
    slot: usize,
}

#[derive(Clone, Debug, PartialEq)]
struct ClockInterval {
    start: Duration,
    end: Duration,
    anchor: f64,
    period: Duration,
}

impl ClockInterval {
    fn cycles(&self, time: Duration) -> f64 {
        self.anchor + (time.min(self.end) - self.start).as_secs_f64() / self.period.as_secs_f64()
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct SyncGroupPlan {
    intervals: Vec<ClockInterval>,
    touched_until: Option<Duration>,
}

impl SyncGroupPlan {
    fn elect(participants: &[Participant], mut cycles: f64, mut prior: Duration) -> Self {
        let mut boundaries: Vec<_> = participants
            .iter()
            .flat_map(|p| [p.span.start, p.span.end])
            .collect();
        boundaries.sort_unstable();
        boundaries.dedup();
        let mut plan = Self::default();
        for (i, &start) in boundaries.iter().enumerate() {
            let end = boundaries.get(i + 1).copied().unwrap_or(start);
            let leader = participants
                .iter()
                .filter(|p| {
                    p.span.start <= start
                        && (start < p.span.end || (start == end && p.span.start == start))
                })
                .max_by(|a, b| {
                    a.priority
                        .cmp(&b.priority)
                        .then_with(|| a.weight.total_cmp(&b.weight))
                        .then_with(|| b.slot.cmp(&a.slot))
                });
            let Some(leader) = leader else { continue };
            let period = if leader.priority == 0 && !prior.is_zero() {
                prior
            } else {
                leader.period
            };
            if let Some(last) = plan.intervals.last_mut()
                && last.end == start
                && last.period == period
            {
                last.end = end;
                cycles = last.cycles(end);
                continue;
            }
            let interval = ClockInterval {
                start,
                end,
                period,
                anchor: cycles,
            };
            cycles = interval.cycles(end);
            prior = period;
            plan.intervals.push(interval);
        }
        plan
    }
    fn at(&self, time: Duration) -> Option<&ClockInterval> {
        let count = self.intervals.partition_point(|i| i.start <= time);
        self.intervals.get(count.checked_sub(1)?)
    }
    fn cycles(&self, time: Duration) -> f64 {
        self.at(time)
            .map_or_else(|| self.intervals[0].anchor, |i| i.cycles(time))
    }
    // Integrate only the clock intervals that precede the exit. A destination
    // elected at the boundary cannot change the time needed to reach it.
    fn exit_delay(&self, span: Span, mut left: f64, fallback: Duration) -> Option<Duration> {
        let mut cursor = span.start;
        for interval in self
            .intervals
            .iter()
            .filter(|i| i.end > span.start && i.start < span.end)
        {
            if interval.start > cursor {
                break;
            }
            let end = interval.end.min(span.end);
            let delay = Duration::try_from_secs_f64(left * interval.period.as_secs_f64()).ok()?;
            if delay <= end - cursor {
                return Some(cursor - span.start + delay);
            }
            left -= (end - cursor).as_secs_f64() / interval.period.as_secs_f64();
            cursor = end;
        }
        (cursor - span.start)
            .checked_add(Duration::try_from_secs_f64(left * fallback.as_secs_f64()).ok()?)
    }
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

/// One clock mapping for property markers and both types of notify window.
/// Preserve the playback rate across a Once clamp, even on an oversized tick.
#[derive(Clone, Copy)]
struct ClipTraversal {
    before: Duration,
    after: Duration,
    first: bool,
    speed: f64,
    span: Span,
}
impl ClipTraversal {
    fn new(
        previous: Option<Duration>,
        span: Span,
        sync: Option<SyncStep>,
        rate: f32,
        duration: Duration,
        mode: PropertyPlaybackMode,
    ) -> Result<Self, AnimationGraphError> {
        let sync_time = |value: f64| {
            let value = if (-f64::EPSILON..0.0).contains(&value) {
                0.0
            } else {
                value
            };
            Duration::try_from_secs_f64(value).map_err(|_| {
                AnimationGraphError::InvalidSyncGroup("invalid synchronized clip time")
            })
        };
        let length = clock::duration_cycle_length(duration, mode);
        let (before, raw_end, speed, first) = match sync {
            Some(sync) if finite_period(length, rate).is_some_and(|period| !period.is_zero()) => (
                sync_time(sync.before * length)?,
                sync_time(sync.after * length)?,
                length / sync.period.as_secs_f64(),
                previous.is_none() && sync.before == 0.0,
            ),
            _ => {
                let before = previous.unwrap_or_default();
                let speed = f64::from(rate);
                (
                    before,
                    before.saturating_add(seconds(span.len().as_secs_f64() * speed)),
                    speed,
                    previous.is_none(),
                )
            }
        };
        let mut result = Self {
            before,
            after: raw_end,
            first,
            speed,
            span,
        };
        if mode == PropertyPlaybackMode::Once {
            if raw_end > duration {
                result.span.end = result.crossing(duration.as_nanos());
            }
            result.before = before.min(duration);
            result.after = raw_end.min(duration);
        }
        Ok(result)
    }
    fn crossing(self, offset: u128) -> Duration {
        if self.speed == 0.0 {
            return self.span.start;
        }
        let elapsed = offset.saturating_sub(self.before.as_nanos()) as f64 / (1e9 * self.speed);
        self.span
            .start
            .saturating_add(seconds(elapsed))
            .min(self.span.end)
    }
}

pub(super) struct Evaluation<'a, 's> {
    world: &'a World,
    assets: &'a Assets<PropertyAnimationClip>,
    entity: Entity,
    data: &'a RuntimeGraph,
    clips: &'a [Handle<PropertyAnimationClip>],
    require_healthy_clips: bool,
    root: Option<RootMotionContext>,
    marker_threshold: f64,
    clock: SimClock,
    skip_pose_eval: bool,
    transition_blend_mode: TransitionBlendMode,
    marker_overlays:
        &'a std::collections::HashMap<Handle<PropertyAnimationClip>, Vec<PropertyMarker>>,
    notify_windows: &'a std::collections::HashMap<
        Handle<PropertyAnimationClip>,
        (u64, Vec<AnimNotifyStateWindow>),
    >,
    #[cfg(feature = "skeletal-3d")]
    skeletal_notify_windows: &'a std::collections::HashMap<
        Handle<crate::SkeletalClipAsset>,
        (u64, Vec<AnimNotifyStateWindow>),
    >,
    bindings: &'a Bindings,
    scratch: &'s mut TickScratch,
    marker_budget: MarkerBudget,
    marker_order: usize,
    transitions_left: usize,
    planning: bool,
    participants: std::collections::BTreeMap<String, Vec<Participant>>,
}

impl<'a, 's> Evaluation<'a, 's> {
    pub(super) fn new(
        world: &'a World,
        entity: Entity,
        player: &'a AnimationGraphPlayer,
        asset: &'a ResolvedGraph,
        root: Option<RootMotionContext>,
        skip_pose_eval: bool,
        scratch: &'s mut TickScratch,
    ) -> Self {
        #[cfg(feature = "skeletal-3d")]
        {
            scratch.skeletal_mask_entity = None;
        }
        Self {
            world,
            assets: world.resource::<Assets<PropertyAnimationClip>>(),
            entity,
            data: &asset.graph.0,
            clips: &asset.clips,
            require_healthy_clips: player.runtime.as_ref().is_some_and(|runtime| {
                runtime.asset.handle != asset.handle || runtime.asset.revision != asset.revision
            }),
            root,
            marker_threshold: f64::from(player.marker_threshold),
            clock: player.clock,
            skip_pose_eval,
            transition_blend_mode: player.transition_blend_mode(),
            marker_overlays: &player.marker_overlays,
            notify_windows: &player.notify_windows,
            #[cfg(feature = "skeletal-3d")]
            skeletal_notify_windows: &player.skeletal_notify_windows,
            bindings: &player.bindings,
            scratch,
            // The bounded queue enforces the emission limit in chronological order.
            marker_budget: MarkerBudget::new(usize::MAX, MARKER_SCANS_PER_TICK),
            marker_order: 0,
            transitions_left: TRANSITIONS_PER_TICK,
            planning: false,
            participants: Default::default(),
        }
    }

    pub(super) fn evaluate(mut self, delta: Duration) -> Result<Pose, EvalError> {
        self.prepare_sync_groups(delta)?;
        let pose = self.visit(
            self.data.root(),
            Span {
                start: Duration::ZERO,
                end: delta,
            },
        )?;
        self.commit_sync_groups();
        self.flush_unvisited_notify_windows(delta);
        if self.scratch.notify_event_order > super::NOTIFY_EVENTS_PER_TICK
            || self.scratch.notify_scans > super::NOTIFY_SCANS_PER_TICK
        {
            return Err(AnimationGraphError::NotifyBudgetExceeded.into());
        }
        Ok(pose)
    }

    pub(super) fn slot_sync_group(&self, slot: usize) -> Option<&SyncGroupBinding> {
        self.scratch
            .slot_sync_groups
            .get(&slot)
            .or_else(|| self.data.sync_groups.get(&slot))
    }

    // Run the very same machine transition and fade traversal on isolated clocks.
    // Clip leaves only contribute intervals and influences, never samples or events.
    fn prepare_sync_groups(&mut self, delta: Duration) -> Result<(), EvalError> {
        if self.scratch.slot_sync_groups.is_empty() && self.data.sync_groups.is_empty() {
            return Ok(());
        }
        for &slot in self
            .scratch
            .slot_sync_groups
            .keys()
            .chain(self.data.sync_groups.keys())
        {
            self.data.validate_group_slot(slot)?;
        }
        // Re-evaluate scratch-only previews when a simultaneous participant changes
        // an exit gate. Stop only when the active intervals reproduce themselves.
        for _ in 0..=TRANSITIONS_PER_TICK {
            let mut plan = self.scratch.sync_scratch.take().unwrap_or_default();
            plan.nodes.clone_from(&self.scratch.nodes);
            plan.parameters.clone_from(&self.scratch.parameters);
            plan.consumed.clone_from(&self.scratch.consumed);
            plan.visited_machines
                .clone_from(&self.scratch.visited_machines);
            plan.navigation.clone_from(&self.scratch.navigation);
            plan.slot_sync_groups
                .clone_from(&self.scratch.slot_sync_groups);
            plan.sync_groups.clone_from(&self.scratch.sync_groups);
            plan.clock = self.clock;
            plan.machine_triggers.clear();
            plan.resolved_requests.clear();
            plan.state_event_order = 0;
            plan.state_events.clear();
            plan.inertialize_cut = None;
            plan.sync_group_plans
                .clone_from(&self.scratch.sync_group_plans);
            self.participants.clear();
            plan.influences.clear();
            plan.masks.clear();
            plan.motions.clear();
            std::mem::swap(&mut *plan, self.scratch);
            self.planning = true;
            let result = self.visit(
                self.data.root(),
                Span {
                    start: Duration::ZERO,
                    end: delta,
                },
            );
            self.planning = false;
            self.transitions_left = TRANSITIONS_PER_TICK;
            std::mem::swap(&mut *plan, self.scratch);
            let result = result.map(|pose| plan.poses.recycle(pose));
            self.scratch.sync_scratch = Some(plan);
            result?;
            let mut next = std::collections::BTreeMap::new();
            for (group, participants) in &self.participants {
                let prior = self
                    .scratch
                    .sync_groups
                    .get(group)
                    .copied()
                    .unwrap_or_default();
                next.insert(
                    group.clone(),
                    SyncGroupPlan::elect(participants, prior.cycles, prior.leader_period),
                );
            }
            if next == self.scratch.sync_group_plans {
                return Ok(());
            }
            self.scratch.sync_group_plans = next;
        }
        Err(AnimationGraphError::TransitionLimit.into())
    }

    fn plan_participant(&mut self, slot: usize, span: Span) -> Result<(), EvalError> {
        let Some(binding) = self.slot_sync_group(slot).cloned() else {
            return Ok(());
        };
        let Some(period) = self.cycle_duration(slot)?.filter(|p| !p.is_zero()) else {
            return Ok(());
        };
        let priority = match binding.role {
            SyncGroupRole::Leader => 2,
            SyncGroupRole::Auto => 1,
            SyncGroupRole::Follower => 0,
        };
        let weight = self
            .scratch
            .influences
            .iter()
            .map(|i| (i.at(span.start) + i.at(span.end)) * 0.5)
            .product::<f64>();
        // Fully overridden clocks can follow the group, but cannot lead it.
        if weight <= 0.0 {
            return Ok(());
        }
        self.participants
            .entry(binding.group)
            .or_default()
            .push(Participant {
                span,
                period,
                priority,
                weight,
                slot,
            });
        Ok(())
    }

    fn resolve_sync_group_step(
        &mut self,
        binding: &SyncGroupBinding,
        span: Span,
    ) -> Result<Option<SyncStep>, EvalError> {
        let Some(plan) = self.scratch.sync_group_plans.get_mut(&binding.group) else {
            return Ok(None);
        };
        let before = plan.cycles(span.start);
        let after = plan.cycles(span.end);
        if !before.is_finite() || before < -f64::EPSILON || !after.is_finite() || after < before {
            return Err(
                AnimationGraphError::InvalidSyncGroup("invalid synchronized interval").into(),
            );
        }
        plan.touched_until = Some(plan.touched_until.unwrap_or_default().max(span.end));
        let period = plan.at(span.start).unwrap_or(&plan.intervals[0]).period;
        Ok(Some(SyncStep {
            before: before.max(0.0),
            after: after.max(0.0),
            period,
        }))
    }

    fn commit_sync_groups(&mut self) {
        for (group, plan) in &self.scratch.sync_group_plans {
            let Some(end) = plan.touched_until else {
                continue;
            };
            let Some(last) = plan.at(end) else { continue };
            let cycles = last.cycles(end).max(0.0);
            let entry = self.scratch.sync_groups.entry(group.clone()).or_default();
            entry.cycles = cycles;
            entry.phase = cycles.rem_euclid(1.0);
            entry.leader_period = last.period;
        }
    }

    fn flush_unvisited_notify_windows(&mut self, time: Duration) {
        let entity = self.entity;
        let clock = self.clock;
        self.scratch.notify_scans += self.scratch.active_notify_windows.len();
        let visited = &self.scratch.visited_notify_keys;
        let mut ended = Vec::new();
        self.scratch.active_notify_windows.retain(|key, active| {
            if visited.contains(key) {
                true
            } else {
                ended.push(AnimNotifyStateEvent {
                    entity,
                    clock,
                    play_id: active.play_id,
                    name: active.name.clone(),
                    phase: AnimNotifyStatePhase::End,
                    clip_time: active.last_clip_time,
                    normalized_time: notify_normalized_time(
                        active.last_clip_time,
                        active.start,
                        active.end,
                    ),
                });
                false
            }
        });
        for event in ended {
            self.scratch.queue_notify_state_event(time, event);
        }
    }

    fn visit(&mut self, slot: usize, span: Span) -> Result<Pose, EvalError> {
        let node = &self.data.nodes[slot].kind;
        if self.planning {
            self.plan_participant(slot, span)?;
            if let Some(plan) = self
                .slot_sync_group(slot)
                .and_then(|b| self.scratch.sync_group_plans.get(&b.group))
            {
                let mut pose = self.scratch.poses.take();
                pose.phase_cycles = plan.cycles(span.end) - plan.cycles(span.start);
                return Ok(pose);
            }
            match node {
                Node::Clip(_) => return Ok(self.scratch.poses.take()),
                Node::Blend1D { time_sync, .. } | Node::Blend2D { time_sync, .. } => {
                    if self.slot_sync_group(slot).is_none() && *time_sync != BlendTimeSync::Phase {
                        for (child, weight) in self.blend_weights(slot) {
                            if weight > 0.0 {
                                let pose = self.visit_influenced(
                                    child,
                                    span,
                                    Influence::Constant(weight),
                                )?;
                                self.scratch.poses.recycle(pose);
                            }
                        }
                    }
                    return Ok(self.scratch.poses.take());
                }
                _ => {}
            }
        }
        // An uninterrupted follower can span a leader change in another branch.
        // Each traversal needs a single speed for marker and notify crossing times.
        if let Some(binding) = self.slot_sync_group(slot).cloned()
            && self.scratch.sync_group_plans.contains_key(&binding.group)
        {
            let mut start = span.start;
            let mut motion = None;
            let mut phase_cycles = 0.0;
            loop {
                let end = self.scratch.sync_group_plans[&binding.group]
                    .at(start)
                    .map_or(span.end, |i| i.end.min(span.end));
                let end = if end <= start { span.end } else { end };
                let mut pose = self.visit_node(slot, Span { start, end })?;
                motion = self.scratch.motions.join(motion, pose.motion)?;
                phase_cycles += pose.phase_cycles;
                if end == span.end {
                    pose.motion = motion;
                    pose.phase_cycles = phase_cycles;
                    return Ok(pose);
                }
                self.scratch.poses.recycle(pose);
                start = end;
            }
        }
        self.visit_node(slot, span)
    }

    fn visit_node(&mut self, slot: usize, span: Span) -> Result<Pose, EvalError> {
        match &self.data.nodes[slot].kind {
            Node::Clip(clip) => self.sample_clip(slot, *clip, span, None),
            Node::Blend1D { time_sync, .. } | Node::Blend2D { time_sync, .. } => {
                let weights = self.blend_weights(slot);
                #[cfg(feature = "authoring")]
                if let Some(trace) = &mut self.scratch.preview_weights {
                    trace.insert(slot, weights);
                }
                self.sample_blend(slot, weights, *time_sync, span)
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
                    self.scratch.masks.push(slot);
                }
                let overlay = self.visit_influenced(*layer, span, Influence::Constant(weight));
                if mask.is_some() {
                    self.scratch.masks.pop();
                }
                let mut overlay = overlay?;
                let planar_owner = self
                    .root
                    .filter(RootMotionContext::keeps_owner_plane)
                    .map(|_| self.entity);
                #[cfg(feature = "skeletal-3d")]
                let skeletal_mask_scalar = match (mask.as_ref(), overlay.skeletal.as_ref()) {
                    (Some(mask), Some(upper)) => {
                        Some(self.resolve_skeletal_mask(mask, upper.locals.len())?)
                    }
                    _ => None,
                };
                let fields = self
                    .bindings
                    .with_pending(&self.scratch.pending_bindings)
                    .with_world(self.world, planar_owner);
                base.layer_with_skeletal_mask(
                    &mut overlay,
                    *mode,
                    weight,
                    mask.as_ref(),
                    #[cfg(feature = "skeletal-3d")]
                    skeletal_mask_scalar
                        .map(|scalar| (self.scratch.skeletal_mask_weights.as_slice(), scalar)),
                    fields,
                )?;
                self.scratch.poses.fold_axes(&mut base, fields)?;
                if let Some(motion) = overlay.motion {
                    base.motion = self.scratch.motions.layer(
                        base.motion,
                        motion,
                        *mode,
                        weight,
                        mask.is_some(),
                    )?;
                }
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
        let mut phase_cycles = 0.0;
        let sync = if let Some(binding) = self.slot_sync_group(slot).cloned() {
            if let Some(step) = self.resolve_sync_group_step(&binding, span)? {
                phase_cycles = step.after - step.before;
                let state = &mut self.scratch.nodes[slot];
                match state {
                    NodeState::Blend2D { cycles, .. } => *cycles = step.after,
                    _ => *state = NodeState::Blend { cycles: step.after },
                }
                Some(step)
            } else {
                None
            }
        } else if time_sync == BlendTimeSync::Phase {
            if let Some(period) = self.weighted_period(&weights)? {
                let state = &mut self.scratch.nodes[slot];
                let before = match state {
                    NodeState::Blend { cycles } | NodeState::Blend2D { cycles, .. } => *cycles,
                    _ => 0.0,
                };
                phase_cycles = span.len().as_secs_f64() / period.as_secs_f64();
                let after = before + phase_cycles;
                match state {
                    NodeState::Blend2D { cycles, .. } => *cycles = after,
                    _ => *state = NodeState::Blend { cycles: after },
                }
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
        let mut first = self.visit_blend_child(child, span, weight, sync)?;
        if active.peek().is_none() {
            first.phase_cycles = phase_cycles;
            return Ok(first);
        }
        let mut inputs = self.scratch.poses.take_inputs();
        inputs.push((weight, first));
        for (child, weight) in active {
            match self.visit_blend_child(child, span, weight, sync) {
                Ok(pose) => inputs.push((weight, pose)),
                Err(error) => {
                    self.scratch.poses.recycle_inputs(inputs);
                    return Err(error);
                }
            }
        }
        let fields = self
            .bindings
            .with_pending(&self.scratch.pending_bindings)
            .with_world(self.world, None);
        let motion = if self.root.is_some() {
            let mut motion = MotionBlend::new(self.scratch.masks.len());
            for (weight, pose) in &inputs {
                motion.add(pose.motion, *weight, &self.scratch.motions);
            }
            motion.finish(&mut self.scratch.motions)?
        } else {
            None
        };
        let pose = self.scratch.poses.blend(&mut inputs, fields);
        self.scratch.poses.recycle_inputs(inputs);
        let mut pose = pose?;
        pose.motion = motion;
        pose.phase_cycles = phase_cycles;
        Ok(pose)
    }

    fn visit_blend_child(
        &mut self,
        child: usize,
        span: Span,
        weight: f64,
        sync: Option<SyncStep>,
    ) -> Result<Pose, EvalError> {
        if let Some(sync) = sync
            && let Node::Clip(clip) = self.data.nodes[child].kind
        {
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
        node: ClipNode<ClipLink>,
        span: Span,
        mut sync: Option<SyncStep>,
    ) -> Result<Pose, EvalError> {
        #[cfg(feature = "skeletal-3d")]
        if let ClipLink::Skeletal(handle) = node.clip {
            return self.sample_skeletal_clip(slot, node, handle, span, sync);
        }
        let (handle, clip) = self.clip(node.clip)?;
        let revision = self.assets.slot_revision(handle);
        let (previous, play_id) = match &self.scratch.nodes[slot] {
            NodeState::Clip {
                handle: previous_handle,
                play_id,
                elapsed,
                revision: previous,
            } if *previous_handle == handle && *previous == revision => (Some(*elapsed), *play_id),
            _ => (
                None,
                AnimationPlayId::allocate(self.clock, &mut self.scratch.last_play_id),
            ),
        };
        let mode = node.mode.unwrap_or(clip.mode());
        if sync.is_none()
            && let Some(binding) = self.slot_sync_group(slot).cloned()
        {
            sync = self.resolve_sync_group_step(&binding, span)?;
        }
        let traversal =
            ClipTraversal::new(previous, span, sync, node.speed, clip.duration(), mode)?;
        let ClipTraversal { before, after, .. } = traversal;
        let phase = sample_time(after, clip.duration(), mode);
        let mut pose = self.scratch.poses.take();
        let mut root_tracks = (None, None);
        let mut masked_root_tracks = (None, None);
        for tracks in clip
            .tracks()
            .chunk_by(|a, b| a.target_child == b.target_child)
        {
            let authored = tracks[0].target_child;
            let masked = self
                .scratch
                .masks
                .iter()
                .any(|&slot| bone_mask(self.data, slot).weight(authored) == 0.0);
            if masked && self.root.is_none() {
                continue;
            }
            let target = match authored {
                Some(authored) if masked => {
                    let Ok((_, target)) = scene_target(self.world, self.entity, authored) else {
                        continue;
                    };
                    target
                }
                Some(authored) => scene_target(self.world, self.entity, authored)?.1,
                None => self.entity,
            };
            let is_root = self.root.is_some_and(|root| root.root() == target);
            for track in tracks {
                if nara_scene::cooked::skipped_component(self.world, target, &track.component) {
                    continue;
                }
                let channel = if is_root {
                    match root_channel(track) {
                        Err(_) if masked => None,
                        result => result?,
                    }
                } else {
                    None
                };
                if let Some(channel) = channel {
                    let tracks = if masked {
                        &mut masked_root_tracks
                    } else {
                        &mut root_tracks
                    };
                    match channel {
                        RootChannel::Translation => tracks.0 = Some(track),
                        RootChannel::Rotation => tracks.1 = Some(track),
                    }
                } else if !masked && !self.skip_pose_eval {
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
        let coverage_tracks = [
            root_tracks.0.or(masked_root_tracks.0),
            root_tracks.1.or(masked_root_tracks.1),
        ];
        if let Some(root) = self.root
            && coverage_tracks.iter().any(Option::is_some)
        {
            // Each clip supplies one rigid displacement. Use the stronger root channel if that
            // clip addresses translation and rotation through different aliases.
            let weights = self.scratch.masks.iter().map(|&slot| {
                let mask = bone_mask(self.data, slot);
                coverage_tracks
                    .into_iter()
                    .flatten()
                    .map(|track| f64::from(mask.weight(track.target_child)))
                    .fold(0.0, f64::max)
            });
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
            if !self.skip_pose_eval
                && let (Some(track), Some((value, reference))) =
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
            if !self.skip_pose_eval
                && let (Some(track), Some((value, reference))) =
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
            pose.motion = Some(self.scratch.motions.sample(motion.delta, weights));
        }
        self.scratch.nodes[slot] = NodeState::Clip {
            handle,
            play_id,
            elapsed: after,
            revision,
        };
        if let Some(step) = sync {
            pose.phase_cycles = step.after - step.before;
        }
        if let Some((config_rev, windows)) = self.notify_windows.get(&handle) {
            self.advance_notify_windows(
                slot,
                play_id,
                *config_rev,
                windows,
                clip.duration(),
                mode,
                traversal,
            )?;
        }
        let influences = &self.scratch.influences;
        let maximum: f64 = influences
            .iter()
            .map(|influence| influence.at(span.start).max(influence.at(span.end)))
            .product();
        if (traversal.first || before != after) && maximum > 0.0 && maximum >= self.marker_threshold
        {
            scan_markers(
                MarkerTracks {
                    clip,
                    overlay: self.marker_overlays.get(&handle).map_or(&[], Vec::as_slice),
                },
                mode,
                traversal.first,
                before,
                after,
                &mut self.marker_budget,
                |offset, marker| {
                    let time = traversal.crossing(offset);
                    let events = &mut self.scratch.events;
                    if events.len() == MARKER_EMISSIONS_PER_TICK
                        && events.peek().is_some_and(|last| last.order.0 <= time)
                    {
                        // Later markers in this clip cannot enter the chronological queue.
                        return ControlFlow::Break(());
                    }
                    let weight: f64 = influences
                        .iter()
                        .map(|influence| influence.at(time))
                        .product();
                    if weight > 0.0 && weight >= self.marker_threshold {
                        let order = (time, self.marker_order);
                        self.marker_order += 1;
                        if events.len() == MARKER_EMISSIONS_PER_TICK {
                            events.pop();
                        }
                        events.push(QueuedEvent {
                            order,
                            event: AnimationEvent {
                                entity: self.entity,
                                clip: handle,
                                clock: self.clock,
                                play_id,
                                marker_name: marker.name.clone(),
                                time: marker.time,
                            },
                        });
                        ControlFlow::Continue(true)
                    } else {
                        ControlFlow::Continue(false)
                    }
                },
            );
        }
        Ok(pose)
    }

    fn clip(
        &self,
        link: ClipLink,
    ) -> Result<(Handle<PropertyAnimationClip>, &'a PropertyAnimationClip), EvalError> {
        let handle = match link {
            ClipLink::Direct(handle) => handle,
            ClipLink::Dependency(index) => self.clips[index],
            #[cfg(feature = "skeletal-3d")]
            ClipLink::Skeletal(_) => {
                unreachable!("skeletal clips are dispatched via sample_skeletal_clip")
            }
        };
        let clip = self.assets.get(handle);
        let states = self.world.resource::<AssetStates>();
        if states
            .state(handle.id())
            .is_some_and(|state| matches!(state.load_state(), LoadState::Failed { .. }))
            && (clip.is_none()
                || (self.require_healthy_clips
                    && states.published_slot_revision(handle.id())
                        == Some(&self.assets.slot_revision(handle))))
        {
            return Err(AnimationGraphError::FailedClip(handle).into());
        }
        clip.map(|clip| (handle, clip)).ok_or(EvalError::Pending)
    }

    #[cfg(feature = "skeletal-3d")]
    pub(super) fn skeletal_clip(
        &self,
        handle: Handle<crate::SkeletalClipAsset>,
    ) -> Result<&'a crate::SkeletalClipAsset, EvalError> {
        let assets = self
            .world
            .get_resource::<Assets<crate::SkeletalClipAsset>>()
            .ok_or(EvalError::Pending)?;
        let clip = assets.get(handle);
        let states = self.world.resource::<AssetStates>();
        if states
            .state(handle.id())
            .is_some_and(|state| matches!(state.load_state(), LoadState::Failed { .. }))
            && (clip.is_none()
                || (self.require_healthy_clips
                    && states.published_slot_revision(handle.id())
                        == Some(&assets.slot_revision(handle))))
        {
            return Err(AnimationGraphError::FailedSkeletalClip(handle).into());
        }
        clip.ok_or(EvalError::Pending)
    }

    #[cfg(feature = "skeletal-3d")]
    fn resolve_skeletal_mask(
        &mut self,
        mask: &BoneMask,
        joint_count: usize,
    ) -> Result<f32, EvalError> {
        self.scratch.skeletal_mask_weights.clear();
        self.scratch.skeletal_mask_weights.resize(joint_count, 0.0);
        let scalar_weight = mask.weight(None).clamp(0.0, 1.0);
        if mask.joints.is_empty() {
            return Ok(scalar_weight);
        }
        if self.scratch.skeletal_mask_entity != Some(self.entity) {
            let buf = self.world.get::<crate::SkinPoseBuffer3d>(self.entity);
            let skin = self.world.get::<crate::MeshSkin3d>(self.entity);
            let scene_entities = buf.and_then(crate::SkinPoseBuffer3d::scene_entities);
            if skin.is_none() && scene_entities.is_none() {
                return Err(AnimationGraphError::SkeletalSample(
                    "skeletal layer BoneMask requires MeshSkin3d or SkinPoseBuffer3d scene bindings on the player entity".into(),
                )
                .into());
            }
            let layout = buf
                .map(crate::SkinPoseBuffer3d::layout)
                .or_else(|| skin.and_then(crate::MeshSkin3d::compiled_layout));
            let joints = skin.map_or(&[][..], crate::MeshSkin3d::joints);
            self.scratch.skeletal_mask_lookup.clear();
            if let Some(entities) = scene_entities {
                for (dfs_idx, slot) in entities.iter().enumerate() {
                    if let Some(entity) = *slot {
                        self.scratch
                            .skeletal_mask_lookup
                            .entry(entity)
                            .or_insert(dfs_idx);
                    }
                }
            }
            for (palette_idx, &entity) in joints.iter().enumerate() {
                let dfs_idx = layout
                    .and_then(|l| l.palette_bones().get(palette_idx).map(|b| b.index()))
                    .unwrap_or(palette_idx);
                self.scratch
                    .skeletal_mask_lookup
                    .entry(entity)
                    .or_insert(dfs_idx);
            }
            self.scratch.skeletal_mask_entity = Some(self.entity);
        }
        for (&authored_uuid, &raw_weight) in &mask.joints {
            let Ok((_, target_entity)) = scene_target(self.world, self.entity, authored_uuid)
            else {
                continue;
            };
            if let Some(&dfs_idx) = self.scratch.skeletal_mask_lookup.get(&target_entity)
                && let Some(slot_w) = self.scratch.skeletal_mask_weights.get_mut(dfs_idx)
            {
                *slot_w = slot_w.max(raw_weight.clamp(0.0, 1.0));
            }
        }
        Ok(scalar_weight)
    }

    #[cfg(feature = "skeletal-3d")]
    fn sample_skeletal_clip(
        &mut self,
        slot: usize,
        node: ClipNode<ClipLink>,
        handle: Handle<crate::SkeletalClipAsset>,
        span: Span,
        mut sync: Option<SyncStep>,
    ) -> Result<Pose, EvalError> {
        let assets = self
            .world
            .get_resource::<Assets<crate::SkeletalClipAsset>>()
            .ok_or(EvalError::Pending)?;
        let clip = self.skeletal_clip(handle)?;
        let revision = assets.slot_revision(handle);
        let (previous, play_id) = match &self.scratch.nodes[slot] {
            NodeState::SkeletalClip {
                handle: previous_handle,
                play_id,
                elapsed,
                revision: previous,
            } if *previous_handle == handle && *previous == revision => (Some(*elapsed), *play_id),
            _ => (
                None,
                AnimationPlayId::allocate(self.clock, &mut self.scratch.last_play_id),
            ),
        };
        let default_mode = if clip.is_looping() {
            PropertyPlaybackMode::Loop
        } else {
            PropertyPlaybackMode::Once
        };
        let mode = node.mode.unwrap_or(default_mode);
        let duration = clip.duration();
        if sync.is_none()
            && let Some(binding) = self.slot_sync_group(slot).cloned()
        {
            sync = self.resolve_sync_group_step(&binding, span)?;
        }
        let traversal = ClipTraversal::new(previous, span, sync, node.speed, duration, mode)?;
        let ClipTraversal { before, after, .. } = traversal;
        let phase = sample_time(after, duration, mode);
        let mut pose = self.scratch.poses.take();
        if let Some(step) = sync {
            pose.phase_cycles = step.after - step.before;
        }

        // Parse the validated PCLIP view once for root motion, pose, time-zero ref, and scalars.
        let view = clip.view();

        // Root motion ALWAYS advances deterministically, even on URO skipped ticks.
        let mut planar_residual: Option<(nara_core::Vec3, nara_core::Quat)> = None;
        if let Some(root) = self.root
            && clip.has_root_motion()
        {
            let authored_root = self
                .world
                .get::<crate::graph::RootMotion3d>(self.entity)
                .and_then(crate::graph::RootMotion3d::root);
            let mask_weights =
                self.scratch.masks.iter().map(|&mask_slot| {
                    f64::from(bone_mask(self.data, mask_slot).weight(authored_root))
                });
            let (delta, residual) = root
                .sample_skeletal(clip, &view, mode, before, after, node.mirror)
                .ok_or(AnimationGraphError::NonFiniteSample)?;
            planar_residual = residual;
            pose.motion = Some(self.scratch.motions.sample(delta, mask_weights));
        }

        if !self.skip_pose_eval {
            let joint_count = clip.joint_count();
            let layout = self
                .world
                .get::<crate::SkinPoseBuffer3d>(self.entity)
                .map(crate::SkinPoseBuffer3d::layout)
                .or_else(|| {
                    self.world
                        .get::<crate::MeshSkin3d>(self.entity)
                        .and_then(crate::MeshSkin3d::compiled_layout)
                });
            let (rest_locals, rest_pose, binding) = if let Some(layout) = layout {
                let expected = layout.bone_count();
                let binding = if joint_count == 0 {
                    prepose::ClipBindingRef::Identity { joint_count: 0 }
                } else {
                    layout.resolve_clip_binding(joint_count).ok_or_else(|| {
                            AnimationGraphError::SkeletalSample(format!(
                                "skeletal clip joint count {joint_count} does not match compiled DFS layout {expected}"
                            ))
                        })?
                };
                let scene = layout.scene_skeleton();
                (scene.graph_rest.clone(), scene.rest_local_pose(), binding)
            } else {
                if let Some(skin) = self.world.get::<crate::MeshSkin3d>(self.entity) {
                    let expected = skin.joints().len();
                    if joint_count > 0 && joint_count != expected {
                        return Err(AnimationGraphError::SkeletalSample(format!(
                            "skeletal clip joint count {joint_count} does not match MeshSkin3d joint count {expected}"
                        ))
                        .into());
                    }
                }
                let cache = &mut self.scratch.identity_rest;
                if cache
                    .as_ref()
                    .is_some_and(|(rest, _)| rest.len() != joint_count)
                {
                    *cache = None;
                }
                let (rest, pose) = cache.get_or_insert_with(|| {
                    (
                        vec![afterpose::Transform::IDENTITY; joint_count].into(),
                        prepose::LocalPose::identity(joint_count, true),
                    )
                });
                (
                    rest.clone(),
                    &*pose,
                    prepose::ClipBindingRef::Identity { joint_count },
                )
            };
            let crate::graph::pose::SkeletalPoseOutput {
                mut locals,
                mut ref_locals,
                mut scalars,
                mut ref_scalars,
                rest_locals,
            } = self.scratch.poses.take_skeletal(rest_locals);
            locals.clear();
            locals.extend_from_slice(&rest_locals);
            let is_authored_additive = clip.header().additive_mode != prepose::AdditiveMode::None;
            ref_locals.clear();
            if is_authored_additive {
                ref_locals.resize(rest_locals.len(), afterpose::Transform::IDENTITY);
            } else {
                ref_locals.extend_from_slice(&rest_locals);
            }
            let mirror_slice = |slice: &mut [afterpose::Transform]| {
                for tr in slice {
                    tr.translation.x = -tr.translation.x;
                    tr.rotation = nara_core::Quat::from_xyzw(
                        tr.rotation.x,
                        -tr.rotation.y,
                        -tr.rotation.z,
                        tr.rotation.w,
                    )
                    .normalize();
                }
            };
            if joint_count > 0 {
                let sample_t = clip
                    .sample_time(phase.as_secs_f64())
                    .map_err(|err| AnimationGraphError::SkeletalSample(err.to_string()))?;
                crate::SkeletalClipAsset::sample_view_into_afterpose(
                    &view,
                    sample_t,
                    binding,
                    Some(rest_pose.as_ref()),
                    &mut locals,
                )
                .map_err(|err| AnimationGraphError::SkeletalSample(err.to_string()))?;
                if !is_authored_additive {
                    crate::SkeletalClipAsset::sample_view_into_afterpose(
                        &view,
                        prepose::SampleTime::ZERO,
                        binding,
                        Some(rest_pose.as_ref()),
                        &mut ref_locals,
                    )
                    .map_err(|err| AnimationGraphError::SkeletalSample(err.to_string()))?;
                }
            }
            if node.mirror {
                mirror_slice(&mut locals);
                if !is_authored_additive {
                    mirror_slice(&mut ref_locals);
                }
            }
            if let Some((vertical_delta, tilt_delta)) = planar_residual {
                let target = self.root.as_ref().unwrap().root();
                let scene = self
                    .world
                    .get::<crate::SkinPoseBuffer3d>(self.entity)
                    .and_then(|b| b.scene_entities());
                let skin = self.world.get::<crate::MeshSkin3d>(self.entity);
                let mut candidates = (0..locals.len()).filter(|&i| {
                    let palette =
                        layout.map_or(Some(i), |l| l.dfs_to_palette(afterpose::BoneId(i as u16)));
                    let mapped = scene
                        .and_then(|s| s.get(i).copied().flatten())
                        .or_else(|| skin?.joints().get(palette?).copied());
                    mapped == Some(target)
                });
                let index = if let Some(index) = candidates.next() {
                    candidates.next().is_none().then_some(index)
                } else if target == self.entity
                    && self
                        .world
                        .get::<crate::graph::RootMotion3d>(self.entity)
                        .is_some_and(|m| m.root().is_none())
                {
                    // A model host lives outside its DFS scene node table.
                    let mut roots = (0..locals.len())
                        .filter(|&i| layout.map_or(i == 0, |l| l.parents_u16()[i] == u16::MAX));
                    roots.next().filter(|_| roots.next().is_none())
                } else {
                    None
                }
                .ok_or(AnimationGraphError::InvalidRootMotionBasis)?;
                let root_local = &mut locals[index];
                root_local.translation += vertical_delta;
                root_local.rotation = (root_local.rotation * tilt_delta).normalize();
            }
            let scalar_count = clip.scalar_count();
            scalars.clear();
            scalars.resize(scalar_count, 0.0);
            ref_scalars.clear();
            ref_scalars.resize(scalar_count, 0.0);
            if scalar_count > 0 {
                let sample_t = clip
                    .sample_time(phase.as_secs_f64())
                    .map_err(|err| AnimationGraphError::SkeletalSample(err.to_string()))?;
                view.sample_scalars(sample_t, &mut scalars)
                    .map_err(|err| AnimationGraphError::SkeletalSample(err.to_string()))?;
                if !is_authored_additive {
                    view.sample_scalars(prepose::SampleTime::ZERO, &mut ref_scalars)
                        .map_err(|err| AnimationGraphError::SkeletalSample(err.to_string()))?;
                }
            }
            pose.skeletal = Some(crate::graph::pose::SkeletalPoseOutput {
                locals,
                ref_locals,
                scalars,
                ref_scalars,
                rest_locals,
            });
        }

        self.scratch.nodes[slot] = NodeState::SkeletalClip {
            handle,
            play_id,
            elapsed: after,
            revision,
        };
        if let Some((config_rev, windows)) = self.skeletal_notify_windows.get(&handle) {
            self.advance_notify_windows(
                slot,
                play_id,
                *config_rev,
                windows,
                duration,
                mode,
                traversal,
            )?;
        }
        Ok(pose)
    }

    #[allow(clippy::too_many_arguments)]
    fn advance_notify_windows(
        &mut self,
        slot: usize,
        play_id: AnimationPlayId,
        config_rev: u64,
        windows: &[AnimNotifyStateWindow],
        duration: Duration,
        mode: PropertyPlaybackMode,
        traversal: ClipTraversal,
    ) -> Result<(), EvalError> {
        let ClipTraversal {
            before,
            after,
            span,
            ..
        } = traversal;
        let half = duration.as_nanos().max(1);
        let segments = if mode == PropertyPlaybackMode::Once || duration.is_zero() {
            1
        } else {
            (after.as_nanos() / half).saturating_sub(before.as_nanos() / half) + 1
        };
        let work =
            segments * windows.len() as u128 + self.scratch.active_notify_windows.len() as u128;
        if work + self.scratch.notify_scans as u128 > super::NOTIFY_SCANS_PER_TICK as u128 {
            return Err(AnimationGraphError::NotifyBudgetExceeded.into());
        }
        self.scratch.notify_scans += work as usize;

        // Flush any active windows from an older config revision on this (slot, play_id)
        // at `span.start` so replacing/shrinking windows emits `End` before any new `Begin`.
        let entity = self.entity;
        let clock = self.clock;
        let mut stale_ended = Vec::new();
        self.scratch.active_notify_windows.retain(|key, active| {
            if key.slot == slot
                && key.play_id_clock == play_id.0 as u8
                && key.play_id_seq == play_id.1
                && (key.config_rev != config_rev || key.window_index >= windows.len())
            {
                stale_ended.push(AnimNotifyStateEvent {
                    entity,
                    clock,
                    play_id: active.play_id,
                    name: active.name.clone(),
                    phase: AnimNotifyStatePhase::End,
                    clip_time: active.last_clip_time,
                    normalized_time: notify_normalized_time(
                        active.last_clip_time,
                        active.start,
                        active.end,
                    ),
                });
                false
            } else {
                true
            }
        });
        for event in stale_ended {
            self.scratch.queue_notify_state_event(span.start, event);
        }

        let before_ns = before.as_nanos();
        let after_ns = after.as_nanos();
        let dur_ns = duration.as_nanos();

        // Decompose `[before, after]` into bounded monotonic directional segments
        // `(u0, u1, p0, p1, forward)` honoring Once, multi-cycle Loop, and PingPong reversal.
        let mut segments: Vec<(u128, u128, u128, u128, bool)> = Vec::new();
        if dur_ns == 0 {
            segments.push((before_ns, after_ns, 0, 0, true));
        } else if before_ns == after_ns {
            let p = sample_time(after, duration, mode).as_nanos();
            segments.push((before_ns, after_ns, p, p, true));
        } else {
            match mode {
                PropertyPlaybackMode::Once => {
                    segments.push((
                        before_ns,
                        after_ns,
                        before_ns.min(dur_ns),
                        after_ns.min(dur_ns),
                        true,
                    ));
                }
                PropertyPlaybackMode::Loop => {
                    let start_cycle = before_ns / dur_ns;
                    let end_cycle = after_ns / dur_ns;
                    for cycle in start_cycle..=end_cycle {
                        let c_start = cycle * dur_ns;
                        let c_end = (cycle + 1) * dur_ns;
                        let seg_u0 = before_ns.max(c_start);
                        let seg_u1 = after_ns.min(c_end);
                        if seg_u0 < seg_u1 {
                            segments.push((
                                seg_u0,
                                seg_u1,
                                seg_u0 - c_start,
                                seg_u1 - c_start,
                                true,
                            ));
                        }
                    }
                    if after_ns > before_ns && after_ns.is_multiple_of(dur_ns) {
                        segments.push((after_ns, after_ns, 0, 0, true));
                    }
                }
                PropertyPlaybackMode::PingPong => {
                    let start_half = before_ns / dur_ns;
                    let end_half = after_ns / dur_ns;
                    for half in start_half..=end_half {
                        let h_start = half * dur_ns;
                        let h_end = (half + 1) * dur_ns;
                        let seg_u0 = before_ns.max(h_start);
                        let seg_u1 = after_ns.min(h_end);
                        if seg_u0 < seg_u1 {
                            let forward = half.is_multiple_of(2);
                            let (p0, p1) = if forward {
                                (seg_u0 - h_start, seg_u1 - h_start)
                            } else {
                                (dur_ns - (seg_u0 - h_start), dur_ns - (seg_u1 - h_start))
                            };
                            segments.push((seg_u0, seg_u1, p0, p1, forward));
                        }
                    }
                }
            }
        }

        let span_time_for_u = |u| traversal.crossing(u);
        let threshold = self.marker_threshold;
        let final_phase = sample_time(after, duration, mode);

        for (window_index, win) in windows.iter().enumerate() {
            if self.scratch.notify_event_order > super::NOTIFY_EVENTS_PER_TICK {
                return Err(AnimationGraphError::NotifyBudgetExceeded.into());
            }
            let key = NotifyWindowKey {
                slot,
                play_id_clock: play_id.0 as u8,
                play_id_seq: play_id.1,
                config_rev,
                window_index,
            };
            self.scratch.visited_notify_keys.insert(key);
            let win_s = win.start.as_nanos();
            let win_e = win.end.as_nanos();
            let mut is_active = self.scratch.active_notify_windows.contains_key(&key);
            let mut emitted_boundary = false;

            for &(u0, u1, p0, p1, forward) in &segments {
                let time_at_p = |p_target: u128| -> Duration {
                    if p1 == p0 || u1 <= u0 {
                        return span_time_for_u(u0);
                    }
                    let u = if forward {
                        u0 + p_target.saturating_sub(p0)
                    } else {
                        u0 + p0.saturating_sub(p_target)
                    };
                    span_time_for_u(u.min(u1))
                };
                if forward {
                    if !is_active {
                        if p0 >= win_s && p0 < win_e {
                            let t_enter = span_time_for_u(u0);
                            let w: f64 = self
                                .scratch
                                .influences
                                .iter()
                                .map(|inf| inf.at(t_enter))
                                .product();
                            if w > 0.0 && w >= threshold {
                                let clip_t = Duration::from_nanos_u128(p0);
                                self.scratch.queue_notify_state_event(
                                    t_enter,
                                    AnimNotifyStateEvent {
                                        entity,
                                        clock,
                                        play_id,
                                        name: win.name.clone(),
                                        phase: AnimNotifyStatePhase::Begin,
                                        clip_time: clip_t,
                                        normalized_time: notify_normalized_time(
                                            clip_t, win.start, win.end,
                                        ),
                                    },
                                );
                                is_active = true;
                                emitted_boundary = true;
                            }
                        } else if p0 < win_s && p1 >= win_s {
                            let t_enter = time_at_p(win_s);
                            let w: f64 = self
                                .scratch
                                .influences
                                .iter()
                                .map(|inf| inf.at(t_enter))
                                .product();
                            if w > 0.0 && w >= threshold {
                                self.scratch.queue_notify_state_event(
                                    t_enter,
                                    AnimNotifyStateEvent {
                                        entity,
                                        clock,
                                        play_id,
                                        name: win.name.clone(),
                                        phase: AnimNotifyStatePhase::Begin,
                                        clip_time: win.start,
                                        normalized_time: 0.0,
                                    },
                                );
                                is_active = true;
                                emitted_boundary = true;
                            }
                        }
                    }
                    if is_active && p1 >= win_e {
                        let t_exit = time_at_p(win_e);
                        self.scratch.queue_notify_state_event(
                            t_exit,
                            AnimNotifyStateEvent {
                                entity,
                                clock,
                                play_id,
                                name: win.name.clone(),
                                phase: AnimNotifyStatePhase::End,
                                clip_time: win.end,
                                normalized_time: 1.0,
                            },
                        );
                        is_active = false;
                        emitted_boundary = true;
                    }
                } else {
                    if !is_active {
                        if p0 > win_s && p0 < win_e {
                            let t_enter = span_time_for_u(u0);
                            let w: f64 = self
                                .scratch
                                .influences
                                .iter()
                                .map(|inf| inf.at(t_enter))
                                .product();
                            if w > 0.0 && w >= threshold {
                                let clip_t = Duration::from_nanos_u128(p0);
                                self.scratch.queue_notify_state_event(
                                    t_enter,
                                    AnimNotifyStateEvent {
                                        entity,
                                        clock,
                                        play_id,
                                        name: win.name.clone(),
                                        phase: AnimNotifyStatePhase::Begin,
                                        clip_time: clip_t,
                                        normalized_time: notify_normalized_time(
                                            clip_t, win.start, win.end,
                                        ),
                                    },
                                );
                                is_active = true;
                                emitted_boundary = true;
                            }
                        } else if p0 >= win_e && p1 < win_e {
                            let t_enter = time_at_p(win_e);
                            let w: f64 = self
                                .scratch
                                .influences
                                .iter()
                                .map(|inf| inf.at(t_enter))
                                .product();
                            if w > 0.0 && w >= threshold {
                                self.scratch.queue_notify_state_event(
                                    t_enter,
                                    AnimNotifyStateEvent {
                                        entity,
                                        clock,
                                        play_id,
                                        name: win.name.clone(),
                                        phase: AnimNotifyStatePhase::Begin,
                                        clip_time: win.end,
                                        normalized_time: 1.0,
                                    },
                                );
                                is_active = true;
                                emitted_boundary = true;
                            }
                        }
                    }
                    if is_active && p1 <= win_s {
                        let t_exit = time_at_p(win_s);
                        self.scratch.queue_notify_state_event(
                            t_exit,
                            AnimNotifyStateEvent {
                                entity,
                                clock,
                                play_id,
                                name: win.name.clone(),
                                phase: AnimNotifyStatePhase::End,
                                clip_time: win.start,
                                normalized_time: 0.0,
                            },
                        );
                        is_active = false;
                        emitted_boundary = true;
                    }
                }
            }

            if is_active {
                let end_weight: f64 = self
                    .scratch
                    .influences
                    .iter()
                    .map(|inf| inf.at(span.end))
                    .product();
                if end_weight <= 0.0 || end_weight < threshold {
                    self.scratch.active_notify_windows.remove(&key);
                    let end_time = final_phase.min(win.end);
                    self.scratch.queue_notify_state_event(
                        span.end,
                        AnimNotifyStateEvent {
                            entity,
                            clock,
                            play_id,
                            name: win.name.clone(),
                            phase: AnimNotifyStatePhase::End,
                            clip_time: end_time,
                            normalized_time: notify_normalized_time(end_time, win.start, win.end),
                        },
                    );
                } else {
                    self.scratch.active_notify_windows.insert(
                        key,
                        ActiveNotifyWindow {
                            play_id,
                            name: win.name.clone(),
                            start: win.start,
                            end: win.end,
                            last_clip_time: final_phase,
                        },
                    );
                    if !emitted_boundary {
                        self.scratch.queue_notify_state_event(
                            span.end,
                            AnimNotifyStateEvent {
                                entity,
                                clock,
                                play_id,
                                name: win.name.clone(),
                                phase: AnimNotifyStatePhase::Tick,
                                clip_time: final_phase,
                                normalized_time: notify_normalized_time(
                                    final_phase,
                                    win.start,
                                    win.end,
                                ),
                            },
                        );
                    }
                }
            } else {
                self.scratch.active_notify_windows.remove(&key);
            }
        }
        Ok(())
    }

    fn blend_weights(&mut self, slot: usize) -> [(usize, f64); 3] {
        match &self.data.nodes[slot].kind {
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
            } => {
                let query = Vec2::new(self.float(*x), self.float(*y));
                let state = &mut self.scratch.nodes[slot];
                if !matches!(state, NodeState::Blend2D { .. }) {
                    *state = NodeState::Blend2D {
                        cycles: 0.0,
                        face: None,
                        hull_edge: None,
                    };
                }
                let NodeState::Blend2D {
                    face, hull_edge, ..
                } = state
                else {
                    unreachable!()
                };
                space
                    .weights_with_hint(query, face, hull_edge)
                    .map(|(index, weight)| (children[index], weight))
            }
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
}

fn seconds(value: f64) -> Duration {
    Duration::try_from_secs_f64(value).unwrap_or(Duration::MAX)
}

fn bone_mask(graph: &RuntimeGraph, slot: usize) -> &BoneMask {
    let Node::Layer {
        mask: Some(mask), ..
    } = &graph.nodes[slot].kind
    else {
        unreachable!("an active mask belongs to a layer")
    };
    mask
}
