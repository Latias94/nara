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

use clock::{cycle_length, finite_period};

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
    before: f64,
    after: f64,
    period: Duration,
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
    notify_windows:
        &'a std::collections::HashMap<Handle<PropertyAnimationClip>, Vec<AnimNotifyStateWindow>>,
    #[cfg(feature = "skeletal-3d")]
    skeletal_notify_windows:
        &'a std::collections::HashMap<Handle<crate::SkeletalClipAsset>, Vec<AnimNotifyStateWindow>>,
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
        asset: &'a ResolvedGraph,
        root: Option<RootMotionContext>,
        skip_pose_eval: bool,
        scratch: &'s mut TickScratch,
    ) -> Self {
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
            transition_blend_mode: player.transition_blend_mode,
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
        }
    }

    pub(super) fn evaluate(mut self, delta: Duration) -> Result<Pose, EvalError> {
        let pose = self.visit(
            self.data.root(),
            Span {
                start: Duration::ZERO,
                end: delta,
            },
        )?;
        self.flush_unvisited_notify_windows();
        Ok(pose)
    }

    pub(super) fn slot_sync_group(&self, slot: usize) -> Option<&SyncGroupBinding> {
        self.scratch
            .slot_sync_groups
            .get(&slot)
            .or_else(|| self.data.sync_groups.get(&slot))
    }

    pub(super) fn resolve_sync_group_step(
        &mut self,
        binding: &SyncGroupBinding,
        own_period: Option<Duration>,
        span: Span,
    ) -> Option<SyncStep> {
        let key = (binding.group.clone(), span.start, span.end);
        if let Some(&existing) = self.scratch.sync_group_steps.get(&key) {
            return Some(existing);
        }
        let entry = self
            .scratch
            .sync_groups
            .entry(binding.group.clone())
            .or_default();
        let period = match binding.role {
            SyncGroupRole::Follower if !entry.leader_period.is_zero() => entry.leader_period,
            _ => own_period
                .filter(|period| !period.is_zero())
                .or((!entry.leader_period.is_zero()).then_some(entry.leader_period))?,
        };
        let before = entry.cycles;
        let delta_cycles = span.len().as_secs_f64() / period.as_secs_f64();
        let after = before + delta_cycles;
        entry.cycles = after;
        entry.phase = after.rem_euclid(1.0);
        entry.leader_period = period;
        let step = SyncStep {
            before,
            after,
            period,
        };
        self.scratch.sync_group_steps.insert(key, step);
        Some(step)
    }

    fn flush_unvisited_notify_windows(&mut self) {
        let entity = self.entity;
        let clock = self.clock;
        let visited = &self.scratch.visited_notify_slots;
        let mut ended = Vec::new();
        self.scratch.active_notify_windows.retain(|key, active| {
            if visited.contains(&(key.slot, active.play_id)) {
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
        self.scratch.notify_state_events.extend(ended);
    }

    fn visit(&mut self, slot: usize, span: Span) -> Result<Pose, EvalError> {
        let node = &self.data.nodes[slot].kind;
        match node {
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
                let fields = self
                    .bindings
                    .with_pending(&self.scratch.pending_bindings)
                    .with_world(self.world, planar_owner);
                base.layer(&mut overlay, *mode, weight, mask.as_ref(), fields)?;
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
            let own_period = self.weighted_period(&weights)?;
            if let Some(step) = self.resolve_sync_group_step(&binding, own_period, span) {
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
        let length = cycle_length(clip, mode);
        if sync.is_none()
            && let Some(binding) = self.slot_sync_group(slot).cloned()
        {
            sync = self.resolve_sync_group_step(&binding, finite_period(length, node.speed), span);
        }
        let (before, mut after, speed, first) = match sync {
            Some(sync)
                if finite_period(length, node.speed).is_some_and(|period| !period.is_zero()) =>
            {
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
        if let Some(windows) = self.notify_windows.get(&handle) {
            self.advance_notify_windows(
                slot,
                play_id,
                windows,
                clip.duration(),
                mode,
                first,
                before,
                after,
                span,
            );
        }
        let influences = &self.scratch.influences;
        let maximum: f64 = influences
            .iter()
            .map(|influence| influence.at(span.start).max(influence.at(span.end)))
            .product();
        if (first || before != after) && maximum > 0.0 && maximum >= self.marker_threshold {
            scan_markers(
                MarkerTracks {
                    clip,
                    overlay: self.marker_overlays.get(&handle).map_or(&[], Vec::as_slice),
                },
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
        let length = clock::duration_cycle_length(duration, mode);
        if sync.is_none()
            && let Some(binding) = self.slot_sync_group(slot).cloned()
        {
            sync = self.resolve_sync_group_step(&binding, finite_period(length, node.speed), span);
        }
        let (before, mut after, first) = match sync {
            Some(sync)
                if finite_period(length, node.speed).is_some_and(|period| !period.is_zero()) =>
            {
                (
                    seconds(sync.before * length),
                    seconds(sync.after * length),
                    previous.is_none() && sync.before == 0.0,
                )
            }
            _ => {
                let before = previous.unwrap_or_default();
                let speed = f64::from(node.speed);
                (
                    before,
                    before.saturating_add(seconds(span.len().as_secs_f64() * speed)),
                    previous.is_none(),
                )
            }
        };
        let mut before = before;
        if mode == PropertyPlaybackMode::Once {
            before = before.min(duration);
            after = after.min(duration);
        }
        let phase = sample_time(after, duration, mode);
        let mut pose = self.scratch.poses.take();

        // Root motion ALWAYS advances deterministically, even on URO skipped ticks.
        if let Some(root) = self.root
            && clip.has_root_motion()
            && before != after
        {
            let rm_delta = clip
                .sample_root_delta(before.as_secs_f64(), after.as_secs_f64())
                .map_err(|err| AnimationGraphError::SkeletalSample(err.to_string()))?;
            let mut translation = rm_delta.translation;
            let mut rotation = rm_delta.rotation;
            if !translation.is_finite() || !rotation.is_finite() {
                return Err(AnimationGraphError::NonFiniteSample.into());
            }
            if node.mirror {
                translation.x = -translation.x;
                rotation =
                    nara_core::Quat::from_xyzw(rotation.x, -rotation.y, -rotation.z, rotation.w)
                        .normalize();
            }
            if root.mode() == crate::graph::RootMotionMode::PlanarXZAndYaw {
                translation.y = 0.0;
                let twist_y = nara_core::Quat::from_xyzw(0.0, rotation.y, 0.0, rotation.w);
                rotation = if twist_y.length_squared() > 1e-12 {
                    twist_y.normalize()
                } else {
                    nara_core::Quat::IDENTITY
                };
            }
            let delta = crate::graph::RootMotionDelta {
                translation,
                rotation,
            };
            let mask_weights = self.scratch.masks.iter().map(|_| 1.0_f64);
            pose.motion = Some(self.scratch.motions.sample(delta, mask_weights));
        }

        if !self.skip_pose_eval {
            let joint_count = clip.joint_count();
            let rest_locals: Vec<afterpose::Transform> = self
                .world
                .get::<crate::SkinPoseBuffer3d>(self.entity)
                .filter(|buf| buf.layout().afterpose_skeleton().len() == joint_count)
                .map(|buf| buf.layout().afterpose_skeleton().rest_locals().to_vec())
                .unwrap_or_else(|| vec![afterpose::Transform::IDENTITY; joint_count]);
            let rest_prepose: Vec<prepose::Transform> = rest_locals
                .iter()
                .copied()
                .map(crate::skeletal_clip::afterpose_to_prepose_transform)
                .collect();
            let rest_pose = prepose::LocalPose::from_transforms(&rest_prepose);
            let mut locals = rest_locals.clone();
            if joint_count > 0 {
                clip.sample_into_afterpose(
                    phase.as_secs_f64(),
                    prepose::ClipBindingRef::Identity { joint_count },
                    Some(rest_pose.as_ref()),
                    &mut locals,
                )
                .map_err(|err| AnimationGraphError::SkeletalSample(err.to_string()))?;
            }
            if node.mirror {
                for tr in &mut locals {
                    tr.translation.x = -tr.translation.x;
                    tr.rotation = nara_core::Quat::from_xyzw(
                        tr.rotation.x,
                        -tr.rotation.y,
                        -tr.rotation.z,
                        tr.rotation.w,
                    )
                    .normalize();
                }
            }
            let mut scalars = vec![0.0_f32; clip.scalar_count()];
            if !scalars.is_empty() {
                clip.sample_scalars(phase.as_secs_f64(), &mut scalars)
                    .map_err(|err| AnimationGraphError::SkeletalSample(err.to_string()))?;
            }
            pose.skeletal = Some(crate::graph::pose::SkeletalPoseOutput {
                locals,
                scalars,
                rest_locals,
            });
        }

        self.scratch.nodes[slot] = NodeState::SkeletalClip {
            handle,
            play_id,
            elapsed: after,
            revision,
        };
        if let Some(windows) = self.skeletal_notify_windows.get(&handle) {
            self.advance_notify_windows(
                slot, play_id, windows, duration, mode, first, before, after, span,
            );
        }
        Ok(pose)
    }

    #[allow(clippy::too_many_arguments)]
    fn advance_notify_windows(
        &mut self,
        slot: usize,
        play_id: AnimationPlayId,
        windows: &[AnimNotifyStateWindow],
        duration: Duration,
        mode: PropertyPlaybackMode,
        first: bool,
        before: Duration,
        after: Duration,
        span: Span,
    ) {
        self.scratch.visited_notify_slots.insert((slot, play_id));
        let end_weight: f64 = self
            .scratch
            .influences
            .iter()
            .map(|influence| influence.at(span.end))
            .product();
        let eligible = end_weight > 0.0 && end_weight >= self.marker_threshold;
        let before_phase = sample_time(before, duration, mode);
        let after_phase = sample_time(after, duration, mode);
        let wrapped = mode == PropertyPlaybackMode::Loop
            && !duration.is_zero()
            && (after.as_nanos() / duration.as_nanos()) > (before.as_nanos() / duration.as_nanos());

        for (window_index, win) in windows.iter().enumerate() {
            let key = NotifyWindowKey {
                slot,
                play_id_clock: play_id.0 as u8,
                play_id_seq: play_id.1,
                window_index,
            };
            let was_active = self.scratch.active_notify_windows.contains_key(&key);
            let in_window = eligible && after_phase >= win.start && after_phase < win.end;

            if was_active {
                if wrapped {
                    self.scratch.active_notify_windows.remove(&key);
                    self.scratch.notify_state_events.push(AnimNotifyStateEvent {
                        entity: self.entity,
                        clock: self.clock,
                        play_id,
                        name: win.name.clone(),
                        phase: AnimNotifyStatePhase::End,
                        clip_time: win.end,
                        normalized_time: 1.0,
                    });
                    if in_window {
                        self.scratch.active_notify_windows.insert(
                            key,
                            ActiveNotifyWindow {
                                play_id,
                                name: win.name.clone(),
                                start: win.start,
                                end: win.end,
                                last_clip_time: after_phase,
                            },
                        );
                        self.scratch.notify_state_events.push(AnimNotifyStateEvent {
                            entity: self.entity,
                            clock: self.clock,
                            play_id,
                            name: win.name.clone(),
                            phase: AnimNotifyStatePhase::Begin,
                            clip_time: after_phase,
                            normalized_time: notify_normalized_time(
                                after_phase,
                                win.start,
                                win.end,
                            ),
                        });
                    } else if eligible && after_phase >= win.end {
                        self.scratch.notify_state_events.push(AnimNotifyStateEvent {
                            entity: self.entity,
                            clock: self.clock,
                            play_id,
                            name: win.name.clone(),
                            phase: AnimNotifyStatePhase::Begin,
                            clip_time: win.start,
                            normalized_time: 0.0,
                        });
                        self.scratch.notify_state_events.push(AnimNotifyStateEvent {
                            entity: self.entity,
                            clock: self.clock,
                            play_id,
                            name: win.name.clone(),
                            phase: AnimNotifyStatePhase::End,
                            clip_time: win.end,
                            normalized_time: 1.0,
                        });
                    }
                } else if in_window {
                    if let Some(entry) = self.scratch.active_notify_windows.get_mut(&key) {
                        entry.last_clip_time = after_phase;
                    }
                    self.scratch.notify_state_events.push(AnimNotifyStateEvent {
                        entity: self.entity,
                        clock: self.clock,
                        play_id,
                        name: win.name.clone(),
                        phase: AnimNotifyStatePhase::Tick,
                        clip_time: after_phase,
                        normalized_time: notify_normalized_time(after_phase, win.start, win.end),
                    });
                } else {
                    self.scratch.active_notify_windows.remove(&key);
                    let end_time = if !eligible {
                        after_phase.min(win.end)
                    } else {
                        win.end
                    };
                    self.scratch.notify_state_events.push(AnimNotifyStateEvent {
                        entity: self.entity,
                        clock: self.clock,
                        play_id,
                        name: win.name.clone(),
                        phase: AnimNotifyStatePhase::End,
                        clip_time: end_time,
                        normalized_time: notify_normalized_time(end_time, win.start, win.end),
                    });
                }
            } else if in_window {
                self.scratch.active_notify_windows.insert(
                    key,
                    ActiveNotifyWindow {
                        play_id,
                        name: win.name.clone(),
                        start: win.start,
                        end: win.end,
                        last_clip_time: after_phase,
                    },
                );
                self.scratch.notify_state_events.push(AnimNotifyStateEvent {
                    entity: self.entity,
                    clock: self.clock,
                    play_id,
                    name: win.name.clone(),
                    phase: AnimNotifyStatePhase::Begin,
                    clip_time: after_phase,
                    normalized_time: notify_normalized_time(after_phase, win.start, win.end),
                });
            } else if eligible && !first {
                let jumped = if wrapped {
                    before_phase < win.start || after_phase >= win.end
                } else {
                    before_phase < win.start && after_phase >= win.end
                };
                if jumped {
                    self.scratch.notify_state_events.push(AnimNotifyStateEvent {
                        entity: self.entity,
                        clock: self.clock,
                        play_id,
                        name: win.name.clone(),
                        phase: AnimNotifyStatePhase::Begin,
                        clip_time: win.start,
                        normalized_time: 0.0,
                    });
                    self.scratch.notify_state_events.push(AnimNotifyStateEvent {
                        entity: self.entity,
                        clock: self.clock,
                        play_id,
                        name: win.name.clone(),
                        phase: AnimNotifyStatePhase::End,
                        clip_time: win.end,
                        normalized_time: 1.0,
                    });
                }
            }
        }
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
