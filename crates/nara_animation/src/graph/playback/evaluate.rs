use std::{ops::ControlFlow, time::Duration};

use nara_app::SimClock;
use nara_asset::{AssetStates, Assets, Handle, LoadState};
use nara_core::Vec2;
use nara_ecs::{Entity, World};

use super::{AnimationGraphPlayer, EvalError, NodeState, QueuedEvent, ResolvedGraph, TickScratch};
use crate::{
    KeyframeValue, PropertyAnimationClip, PropertyMarker, PropertyPlaybackMode,
    graph::{
        AnimParam, AnimationEvent, AnimationGraphError, AnimationPlayId, BlendTimeSync, BoneMask,
        ClipNode, LayerMode,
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
    marker_overlays:
        &'a std::collections::HashMap<Handle<PropertyAnimationClip>, Vec<PropertyMarker>>,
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
            marker_overlays: &player.marker_overlays,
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
        let sync = if time_sync == BlendTimeSync::Phase {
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
        node: ClipNode<ClipLink>,
        span: Span,
        sync: Option<SyncStep>,
    ) -> Result<Pose, EvalError> {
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
                } else if !masked {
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
            pose.motion = Some(self.scratch.motions.sample(motion.delta, weights));
        }
        self.scratch.nodes[slot] = NodeState::Clip {
            handle,
            play_id,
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
