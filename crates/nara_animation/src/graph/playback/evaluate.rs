use std::{ops::ControlFlow, time::Duration};

use nara_app::SimClock;
use nara_asset::{AssetStates, Assets, Handle, LoadState};
use nara_core::Vec2;
use nara_ecs::{Entity, World};

use super::{
    ActiveNotifyWindow, AnimationGraphPlayer, EvalError, GraphClipHandle, NodeState,
    NotifyWindowKey, QueuedEvent, ResolvedGraph, TickScratch, notify_normalized_time,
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

mod blend;
mod clock;
mod machine;
mod notify;
mod property;
#[cfg(feature = "skeletal-3d")]
mod skeletal;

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
pub(super) struct Participant {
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

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct SyncGroupPlanSet(Vec<(String, SyncGroupPlan)>);

impl SyncGroupPlanSet {
    pub(super) fn clear_into(&mut self, pool: &mut Vec<(String, SyncGroupPlan)>) {
        for (group, mut plan) in self.0.drain(..) {
            plan.intervals.clear();
            plan.touched_until = None;
            pool.push((group, plan));
        }
    }

    pub(super) fn clone_from_reusing(
        &mut self,
        src: &Self,
        pool: &mut Vec<(String, SyncGroupPlan)>,
    ) {
        self.clear_into(pool);
        for (group, plan) in &src.0 {
            let (mut key, mut dst) = pool.pop().unwrap_or_default();
            key.clear();
            key.push_str(group);
            dst.intervals.clone_from(&plan.intervals);
            dst.touched_until = plan.touched_until;
            self.0.push((key, dst));
        }
    }

    pub(super) fn get(&self, group: &str) -> Option<&SyncGroupPlan> {
        self.0
            .binary_search_by(|(name, _)| name.as_str().cmp(group))
            .ok()
            .map(|idx| &self.0[idx].1)
    }

    pub(super) fn get_mut(&mut self, group: &str) -> Option<&mut SyncGroupPlan> {
        self.0
            .binary_search_by(|(name, _)| name.as_str().cmp(group))
            .ok()
            .map(|idx| &mut self.0[idx].1)
    }

    pub(super) fn contains_key(&self, group: &str) -> bool {
        self.0
            .binary_search_by(|(name, _)| name.as_str().cmp(group))
            .is_ok()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&str, &SyncGroupPlan)> {
        self.0.iter().map(|(name, plan)| (name.as_str(), plan))
    }

    fn push_sorted(&mut self, group: String, plan: SyncGroupPlan) {
        debug_assert!(
            self.0
                .last()
                .is_none_or(|(prev, _)| prev.as_str() < group.as_str())
        );
        self.0.push((group, plan));
    }
}

impl SyncGroupPlan {
    fn elect_into(
        participants: &[Participant],
        mut cycles: f64,
        mut prior: Duration,
        boundaries: &mut Vec<Duration>,
        plan: &mut Self,
    ) {
        boundaries.clear();
        boundaries.extend(participants.iter().flat_map(|p| [p.span.start, p.span.end]));
        boundaries.sort_unstable();
        boundaries.dedup();
        plan.intervals.clear();
        plan.touched_until = None;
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
    }
    fn at(&self, time: Duration) -> Option<&ClockInterval> {
        let count = self.intervals.partition_point(|i| i.start <= time);
        self.intervals.get(count.checked_sub(1)?)
    }
    // at() retains the preceding clock in gaps to freeze phase. Traversal
    // must still stop where a later leader takes over.
    fn segment_end(&self, start: Duration, end: Duration) -> Duration {
        let next = self.intervals.partition_point(|i| i.start <= start);
        self.intervals[..next]
            .last()
            .filter(|i| i.end > start)
            .map(|i| i.end)
            .or_else(|| self.intervals.get(next).map(|i| i.start))
            .map_or(end, |t| t.min(end))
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
                if duration.is_zero() {
                    return to;
                }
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
            Some(sync)
                if !sync.period.is_zero()
                    && finite_period(length, rate).is_some_and(|period| !period.is_zero()) =>
            {
                (
                    sync_time(sync.before * length)?,
                    sync_time(sync.after * length)?,
                    length / sync.period.as_secs_f64(),
                    previous.is_none() && sync.before == 0.0,
                )
            }
            _ => {
                let delta = crate::player::scaled_delta(span.len(), rate);
                let (before, after) = crate::player::playback_interval(
                    previous.unwrap_or_default(),
                    delta,
                    duration,
                    mode,
                );
                (before, after, f64::from(rate), previous.is_none())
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
    notify_windows: &'a super::NotifyWindows,
    bindings: &'a Bindings,
    cached_slot_sync_groups: Option<&'a std::collections::BTreeMap<usize, SyncGroupBinding>>,
    scratch: &'s mut TickScratch,
    marker_budget: MarkerBudget,
    marker_order: usize,
    transitions_left: usize,
    planning: bool,
    consulted_sync_plan_or_transitioned: bool,
    #[cfg(feature = "skeletal-3d")]
    additive_depth: usize,
    participants: Vec<(String, Vec<Participant>)>,
}

impl<'a, 's> Evaluation<'a, 's> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        world: &'a World,
        entity: Entity,
        player: &'a AnimationGraphPlayer,
        asset: &'a ResolvedGraph,
        root: Option<RootMotionContext>,
        skip_pose_eval: bool,
        cached_slot_sync_groups: Option<&'a std::collections::BTreeMap<usize, SyncGroupBinding>>,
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
            bindings: &player.bindings,
            cached_slot_sync_groups,
            scratch,
            // The bounded queue enforces the emission limit in chronological order.
            marker_budget: MarkerBudget::new(usize::MAX, MARKER_SCANS_PER_TICK),
            marker_order: 0,
            transitions_left: TRANSITIONS_PER_TICK,
            planning: false,
            consulted_sync_plan_or_transitioned: false,
            #[cfg(feature = "skeletal-3d")]
            additive_depth: 0,
            participants: Vec::new(),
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
        self.scratch.notify_scans += self.scratch.active_notify_windows.len();
        self.scratch
            .end_windows(self.entity, delta, |key, visited| !visited.contains(key));
        if self.scratch.notify_event_order > super::NOTIFY_EVENTS_PER_TICK
            || self.scratch.notify_scans > super::NOTIFY_SCANS_PER_TICK
        {
            return Err(AnimationGraphError::NotifyBudgetExceeded.into());
        }
        Ok(pose)
    }

    fn slot_sync_overrides(&self) -> &std::collections::BTreeMap<usize, SyncGroupBinding> {
        self.cached_slot_sync_groups
            .unwrap_or(&self.scratch.slot_sync_groups)
    }

    pub(super) fn slot_sync_group(&self, slot: usize) -> Option<&SyncGroupBinding> {
        self.slot_sync_overrides()
            .get(&slot)
            .or_else(|| self.data.sync_groups.get(&slot))
    }

    // Run the very same machine transition and fade traversal on isolated clocks.
    // Clip leaves only contribute intervals and influences, never samples or events.
    fn prepare_sync_groups(&mut self, delta: Duration) -> Result<(), EvalError> {
        if self.slot_sync_overrides().is_empty() && self.data.sync_groups.is_empty() {
            return Ok(());
        }
        for &slot in self
            .slot_sync_overrides()
            .keys()
            .chain(self.data.sync_groups.keys())
        {
            self.data.validate_group_slot(slot)?;
        }
        self.participants = std::mem::take(&mut self.scratch.sync_participants);
        // Re-evaluate scratch-only previews when a simultaneous participant changes
        // an exit gate. Steady-state graphs with no transitions or synced exit-time checks
        // converge in a single planning pass.
        let result = (|| {
            for pass in 0..=TRANSITIONS_PER_TICK {
                #[cfg(test)]
                {
                    self.scratch.sync_plan_passes += 1;
                }
                let mut plan = self.scratch.sync_scratch.take().unwrap_or_default();
                NodeState::copy_clocks(&mut plan.nodes, &self.scratch.nodes);
                plan.parameters.clone_from(&self.scratch.parameters);
                plan.consumed.clone_from(&self.scratch.consumed);
                plan.visited_machines
                    .clone_from(&self.scratch.visited_machines);
                plan.navigation.clone_from(&self.scratch.navigation);
                if self.cached_slot_sync_groups.is_none() {
                    plan.slot_sync_groups
                        .clone_from(&self.scratch.slot_sync_groups);
                }
                plan.sync_groups.clone_from(&self.scratch.sync_groups);
                plan.clock = self.clock;
                plan.machine_triggers.clear();
                plan.resolved_requests.clear();
                plan.state_event_order = 0;
                plan.state_events.clear();
                plan.inertialize_cut = None;
                if pass == 0 {
                    plan.sync_group_plans.clear_into(&mut plan.sync_plan_pool);
                } else {
                    plan.sync_group_plans.clone_from_reusing(
                        &self.scratch.sync_group_plans,
                        &mut plan.sync_plan_pool,
                    );
                }
                for (_, list) in &mut self.participants {
                    list.clear();
                }
                plan.influences.clear();
                plan.masks.clear();
                plan.motions.clear();
                std::mem::swap(&mut *plan, self.scratch);
                self.planning = true;
                self.consulted_sync_plan_or_transitioned = false;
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

                let scratch = &mut *self.scratch;
                scratch
                    .next_sync_group_plans
                    .clear_into(&mut scratch.sync_plan_pool);
                for (group, participants) in &self.participants {
                    if participants.is_empty() {
                        continue;
                    }
                    let prior = scratch.sync_groups.get(group).copied().unwrap_or_default();
                    let (mut key, mut elected) = scratch.sync_plan_pool.pop().unwrap_or_default();
                    key.clear();
                    key.push_str(group);
                    SyncGroupPlan::elect_into(
                        participants,
                        prior.cycles,
                        prior.leader_period,
                        &mut scratch.sync_boundaries,
                        &mut elected,
                    );
                    scratch.next_sync_group_plans.push_sorted(key, elected);
                }
                if pass == 0 && !self.consulted_sync_plan_or_transitioned {
                    std::mem::swap(
                        &mut scratch.sync_group_plans,
                        &mut scratch.next_sync_group_plans,
                    );
                    scratch
                        .next_sync_group_plans
                        .clear_into(&mut scratch.sync_plan_pool);
                    return Ok(());
                }
                if scratch.next_sync_group_plans == scratch.sync_group_plans {
                    scratch
                        .next_sync_group_plans
                        .clear_into(&mut scratch.sync_plan_pool);
                    return Ok(());
                }
                std::mem::swap(
                    &mut scratch.sync_group_plans,
                    &mut scratch.next_sync_group_plans,
                );
                scratch
                    .next_sync_group_plans
                    .clear_into(&mut scratch.sync_plan_pool);
            }
            Err(AnimationGraphError::TransitionLimit.into())
        })();
        self.scratch.sync_participants = std::mem::take(&mut self.participants);
        result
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
        let participant = Participant {
            span,
            period,
            priority,
            weight,
            slot,
        };
        match self
            .participants
            .binary_search_by(|(group, _)| group.as_str().cmp(binding.group.as_str()))
        {
            Ok(idx) => self.participants[idx].1.push(participant),
            Err(idx) => self
                .participants
                .insert(idx, (binding.group, vec![participant])),
        }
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
        let period = plan
            .at(span.start)
            .or_else(|| plan.intervals.first())
            .ok_or(AnimationGraphError::InvalidSyncGroup("empty clock plan"))?
            .period;
        Ok(Some(SyncStep {
            before: before.max(0.0),
            after: after.max(0.0),
            period,
        }))
    }

    fn commit_sync_groups(&mut self) {
        for (group, plan) in self.scratch.sync_group_plans.iter() {
            let Some(end) = plan.touched_until else {
                continue;
            };
            let Some(last) = plan.at(end) else { continue };
            let cycles = last.cycles(end).max(0.0);
            if let Some(entry) = self.scratch.sync_groups.get_mut(group) {
                entry.cycles = cycles;
                entry.phase = cycles.rem_euclid(1.0);
                entry.leader_period = last.period;
            } else {
                self.scratch.sync_groups.insert(
                    group.to_owned(),
                    super::SyncGroupState {
                        cycles,
                        phase: cycles.rem_euclid(1.0),
                        leader_period: last.period,
                    },
                );
            }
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
                    if self.slot_sync_group(slot).is_none() && *time_sync == BlendTimeSync::Phase {
                        let weights = self.blend_weights(slot);
                        let mut pose = self.scratch.poses.take();
                        if let Some(period) = self.weighted_period(&weights)? {
                            pose.phase_cycles = span.len().as_secs_f64() / period.as_secs_f64();
                        }
                        return Ok(pose);
                    }
                    if self.slot_sync_group(slot).is_none() {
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
                let end = self
                    .scratch
                    .sync_group_plans
                    .get(&binding.group)
                    .expect("checked sync group plan")
                    .segment_end(start, span.end);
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
                #[cfg(feature = "skeletal-3d")]
                if *mode == LayerMode::Additive {
                    self.additive_depth += 1;
                }
                let overlay = self.visit_influenced(*layer, span, Influence::Constant(weight));
                #[cfg(feature = "skeletal-3d")]
                if *mode == LayerMode::Additive {
                    self.additive_depth -= 1;
                }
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
                    crate::graph::pose::SkeletalLayer {
                        need_reference: self.additive_depth > 0,
                        mask: skeletal_mask_scalar
                            .map(|scalar| (self.scratch.skeletal_mask_weights.as_slice(), scalar)),
                    },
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

    fn clip(&self, link: ClipLink) -> Result<ResolvedClip<'a>, EvalError> {
        let handle = match link {
            ClipLink::Direct(h) => h,
            ClipLink::Dependency(i) => *self
                .clips
                .get(i)
                .ok_or(AnimationGraphError::InvalidGraph("missing clip dependency"))?,
            #[cfg(feature = "skeletal-3d")]
            ClipLink::Skeletal(h) => {
                let assets = self
                    .world
                    .get_resource::<Assets<crate::SkeletalClipAsset>>()
                    .ok_or(EvalError::Pending)?;
                let (clip, revision) =
                    self.loaded(assets, h, AnimationGraphError::FailedSkeletalClip)?;
                let mode = if clip.is_looping() {
                    PropertyPlaybackMode::Loop
                } else {
                    PropertyPlaybackMode::Once
                };
                return Ok(ResolvedClip {
                    revision,
                    duration: clip.duration(),
                    mode,
                    source: ClipSource::Skeletal(h, clip),
                });
            }
        };
        let (clip, revision) = self.loaded(self.assets, handle, AnimationGraphError::FailedClip)?;
        Ok(ResolvedClip {
            revision,
            duration: clip.duration(),
            mode: clip.mode(),
            source: ClipSource::Property(handle, clip),
        })
    }
    fn loaded<T: Send + Sync + 'static>(
        &self,
        assets: &'a Assets<T>,
        handle: Handle<T>,
        failed: fn(Handle<T>) -> AnimationGraphError,
    ) -> Result<(&'a T, nara_asset::AssetSlotRevision), EvalError> {
        let revision = assets.slot_revision(handle);
        let clip = assets.get(handle);
        let states = self.world.resource::<AssetStates>();
        if states
            .state(handle.id())
            .is_some_and(|s| matches!(s.load_state(), LoadState::Failed { .. }))
            && (clip.is_none()
                || (self.require_healthy_clips
                    && states.published_slot_revision(handle.id()) == Some(&revision)))
        {
            return Err(failed(handle).into());
        }
        Ok((clip.ok_or(EvalError::Pending)?, revision))
    }

    fn sample_clip(
        &mut self,
        slot: usize,
        node: ClipNode<ClipLink>,
        span: Span,
        mut sync: Option<SyncStep>,
    ) -> Result<Pose, EvalError> {
        let ResolvedClip {
            revision,
            duration,
            mode,
            source,
        } = self.clip(node.clip)?;
        let handle = match source {
            ClipSource::Property(h, _) => GraphClipHandle::Property(h),
            #[cfg(feature = "skeletal-3d")]
            ClipSource::Skeletal(h, _) => GraphClipHandle::Skeletal(h),
        };
        let mode = node.mode.unwrap_or(mode);
        let (previous, play_id) = match self.scratch.nodes[slot] {
            NodeState::Clip {
                handle: h,
                revision: r,
                play_id,
                elapsed,
            } if h == handle && r == revision => (Some(elapsed), play_id),
            _ => (
                None,
                AnimationPlayId::allocate(self.clock, &mut self.scratch.last_play_id)?,
            ),
        };
        if sync.is_none()
            && let Some(binding) = self.slot_sync_group(slot).cloned()
        {
            sync = self.resolve_sync_group_step(&binding, span)?;
        }
        let traversal = ClipTraversal::new(previous, span, sync, node.speed, duration, mode)?;
        let sample = ClipSample {
            mode,
            traversal,
            phase: sample_time(traversal.after, duration, mode),
            mirror: node.mirror,
        };
        let mut pose = match source {
            ClipSource::Property(h, clip) => {
                self.sample_property(h, clip, sample, span, play_id)?
            }
            #[cfg(feature = "skeletal-3d")]
            ClipSource::Skeletal(_, clip) => self.sample_skeletal_clip(clip, sample)?,
        };
        self.scratch.nodes[slot] = NodeState::Clip {
            handle,
            play_id,
            elapsed: traversal.after,
            revision,
        };
        if let Some(step) = sync {
            pose.phase_cycles = step.after - step.before;
        }
        if let Some((rev, windows)) = self.notify_windows.get(&handle) {
            self.advance_notify_windows(slot, play_id, *rev, windows, duration, mode, traversal)?;
        }
        Ok(pose)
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

struct ResolvedClip<'a> {
    revision: nara_asset::AssetSlotRevision,
    duration: Duration,
    mode: PropertyPlaybackMode,
    source: ClipSource<'a>,
}
enum ClipSource<'a> {
    Property(Handle<PropertyAnimationClip>, &'a PropertyAnimationClip),
    #[cfg(feature = "skeletal-3d")]
    Skeletal(
        Handle<crate::SkeletalClipAsset>,
        &'a crate::SkeletalClipAsset,
    ),
}
struct ClipSample {
    mode: PropertyPlaybackMode,
    traversal: ClipTraversal,
    phase: Duration,
    mirror: bool,
}

#[test]
fn sync_segments_split_at_leaders_after_leading_and_interior_gaps() {
    let t = Duration::from_secs;
    let plan = SyncGroupPlan {
        intervals: vec![
            ClockInterval {
                start: t(2),
                end: t(4),
                anchor: 0.,
                period: t(1),
            },
            ClockInterval {
                start: t(6),
                end: t(8),
                anchor: 2.,
                period: t(2),
            },
        ],
        touched_until: None,
    };
    assert_eq!(
        [0, 2, 4, 6, 8].map(|s| plan.segment_end(t(s), t(9))),
        [2, 4, 6, 8, 9].map(t)
    );
    assert_eq!(
        [0, 2, 4, 6, 8].map(|s| plan.cycles(t(s))),
        [0., 0., 2., 2., 3.]
    );
}
