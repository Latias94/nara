use super::*;
use crate::{
    AnimationIds, AnimationPlugin, AnimationTargetEntities, PropertyAnimationClip,
    graph::{
        AnimationGraph, AnimationGraphPlayer, AnimationGraphSource, RootMotion3d, RootMotionMode,
        blend_space::BlendSpace2d,
        loader::ClipLink,
        playback::{TickScratch, preview_tick},
    },
};
use AnimationGraphError::{self as Error, InvalidGraph};
use nara_app::App;
use nara_asset::{AssetPlugin, AssetProductRef, add_asset};
use nara_ecs::{ChildOf, Entity};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct PreviewBone {
    pub parent: Option<EntityUuid>,
    pub rest: Transform,
}
#[derive(Clone, Debug)]
pub struct PreviewSocket {
    pub bone: EntityUuid,
    pub offset: Transform,
}
/// A deterministic, side-effect-free controller. Arguments are step start, duration,
/// current world position and requested world displacement. Return applied displacement.
pub type PreviewController = Arc<dyn Fn(Duration, Duration, Vec3, Vec3) -> Vec3 + Send + Sync>;
#[derive(Clone)]
pub struct PreviewRig {
    pub clips: BTreeMap<AssetProductRef, PropertyAnimationClip>,
    /// Unlisted clip targets get identity rest transforms under the owner.
    pub bones: BTreeMap<EntityUuid, PreviewBone>,
    /// Optional painter-order rest for each target UUID. The preview owner uses its own rest.
    pub render_order_rest: BTreeMap<EntityUuid, RenderOrder2d>,
    pub owner_render_order_rest: Option<RenderOrder2d>,
    pub sockets: BTreeMap<String, PreviewSocket>,
    pub root: Option<EntityUuid>,
    pub mode: RootMotionMode,
    pub step: Duration,
    pub controller: PreviewController,
}
impl Default for PreviewRig {
    fn default() -> Self {
        Self {
            clips: BTreeMap::new(),
            bones: BTreeMap::new(),
            render_order_rest: BTreeMap::new(),
            owner_render_order_rest: None,
            sockets: BTreeMap::new(),
            root: None,
            mode: RootMotionMode::default(),
            step: Duration::from_millis(10),
            controller: Arc::new(|_, _, _, d| d),
        }
    }
}

// A fractional display tick must never change the integration grid of the next frame.
struct Checkpoint {
    player: AnimationGraphPlayer,
    poses: Vec<(Entity, Transform, Option<RenderOrder2d>)>,
    counters: AnimationIds,
    time: Duration,
    markers: usize,
    trajectory: usize,
    motion: MotionSample,
}
type Inputs = BTreeMap<Duration, BTreeMap<String, AnimParam>>;
pub struct AnimationGraphPreviewSession {
    app: App,
    owner: Entity,
    bones: BTreeMap<EntityUuid, Entity>,
    ids: BTreeMap<usize, StateEditId>,
    rig: PreviewRig,
    scratch: Box<TickScratch>,
    inputs: Inputs,
    initial: Checkpoint,
    partial: Option<Checkpoint>,
    out: AnimationGraphPreviewSnapshot,
}
impl Checkpoint {
    fn capture(
        app: &App,
        owner: Entity,
        bones: &BTreeMap<EntityUuid, Entity>,
        out: &AnimationGraphPreviewSnapshot,
    ) -> Self {
        let world = app.world();
        Self {
            player: world.get::<AnimationGraphPlayer>(owner).unwrap().clone(),
            poses: bones
                .values()
                .copied()
                .chain([owner])
                .map(|e| {
                    (
                        e,
                        *world.get::<Transform>(e).unwrap(),
                        world.get::<RenderOrder2d>(e).copied(),
                    )
                })
                .collect(),
            counters: world.resource::<AnimationIds>().clone(),
            time: out.playhead,
            markers: out.markers.len(),
            trajectory: out.trajectory.len(),
            motion: out.motion,
        }
    }
    fn restore(
        &self,
        app: &mut App,
        owner: Entity,
        out: &mut AnimationGraphPreviewSnapshot,
    ) -> Result<(), Error> {
        let world = app.world_mut().map_err(failed)?;
        *world.get_mut::<AnimationGraphPlayer>(owner).unwrap() = self.player.clone();
        *world.resource_mut::<AnimationIds>() = self.counters.clone();
        for &(e, pose, order) in &self.poses {
            let mut entity = world.entity_mut(e);
            *entity.get_mut::<Transform>().unwrap() = pose;
            if let Some(order) = order {
                entity.insert(order);
            } else {
                entity.remove::<RenderOrder2d>();
            }
        }
        out.playhead = self.time;
        out.markers.truncate(self.markers);
        out.trajectory.truncate(self.trajectory);
        out.motion = self.motion;
        Ok(())
    }
}
fn failed(e: impl std::fmt::Display) -> Error {
    Error::FailedGraph(e.to_string())
}
impl AnimationGraphPreviewSession {
    pub fn new(graph: &EditableAnimationGraph, rig: PreviewRig) -> Result<Self, Error> {
        Self::with_inputs(graph, rig, &Inputs::new())
    }

    fn with_inputs(
        graph: &EditableAnimationGraph,
        mut rig: PreviewRig,
        inputs: &Inputs,
    ) -> Result<Self, Error> {
        if rig.step.is_zero() {
            return Err(InvalidGraph("zero preview step"));
        }
        let mut ids = BTreeMap::new();
        let source = AnimationGraphSource::compile(graph.document(&mut ids)?)?;
        // Rewinding preserves future keys, even those the initial replay won't visit.
        for (name, &value) in inputs.values().flatten() {
            source.data.parameter(name, value)?;
        }
        let mut app = App::new();
        app.add_plugins((AssetPlugin, AnimationPlugin))
            .map_err(failed)?;
        let world = app.world_mut().map_err(failed)?;
        let mut clips = BTreeMap::new();
        for id in source.clip_dependencies() {
            let clip = rig
                .clips
                .get(id)
                .ok_or_else(|| Error::FailedGraph(format!("missing preview clip {id}")))?;
            for bone in clip.tracks().iter().filter_map(|t| t.target_child) {
                rig.bones.entry(bone).or_insert(PreviewBone {
                    parent: None,
                    rest: Transform::IDENTITY,
                });
            }
            clips.insert(*id, add_asset(world, clip.clone()).map_err(failed)?);
        }
        let data = source.data.map(
            |id| ClipLink::Direct(clips[&id]),
            |points| {
                BlendSpace2d::new(points).ok_or(InvalidGraph("invalid preview blend topology"))
            },
        )?;
        let handle =
            add_asset(world, AnimationGraph(Arc::new(data), Arc::new([]))).map_err(failed)?;
        let owner = world
            .spawn((
                Transform::IDENTITY,
                AnimationGraphPlayer::new(handle),
                RootMotion3d::new(rig.root).with_mode(rig.mode),
            ))
            .id();
        if let Some(order) = rig.owner_render_order_rest {
            world.entity_mut(owner).insert(order);
        }
        for &id in rig.render_order_rest.keys() {
            rig.bones.entry(id).or_insert(PreviewBone {
                parent: None,
                rest: Transform::IDENTITY,
            });
        }
        let mut bones = BTreeMap::new();
        for (&id, bone) in &rig.bones {
            let mut ancestor = Some(id);
            for _ in 0..rig.bones.len() {
                let Some(parent) = ancestor else { break };
                ancestor = rig
                    .bones
                    .get(&parent)
                    .ok_or(InvalidGraph("missing preview parent"))?
                    .parent;
            }
            if ancestor.is_some() || !bone.rest.affine().is_finite() {
                return Err(InvalidGraph("invalid preview hierarchy"));
            }
            let mut entity = world.spawn(bone.rest);
            if let Some(&order) = rig.render_order_rest.get(&id) {
                entity.insert(order);
            }
            bones.insert(id, entity.id());
        }
        if rig.root.is_some_and(|id| !bones.contains_key(&id))
            || rig
                .sockets
                .values()
                .any(|s| !bones.contains_key(&s.bone) || !s.offset.affine().is_finite())
        {
            return Err(InvalidGraph("invalid preview root or socket"));
        }
        for (&id, bone) in &rig.bones {
            world
                .entity_mut(bones[&id])
                .insert(ChildOf(bone.parent.map_or(owner, |p| bones[&p])));
        }
        world
            .entity_mut(owner)
            .insert(AnimationTargetEntities::new(bones.clone()));
        let out = AnimationGraphPreviewSnapshot::default();
        let initial = Checkpoint::capture(&app, owner, &bones, &out);
        let mut session = Self {
            app,
            owner,
            bones,
            ids: ids.into_iter().map(|(id, slot)| (slot, id)).collect(),
            rig,
            scratch: Box::default(),
            initial,
            partial: None,
            inputs: inputs.clone(),
            out,
        };
        session.tick(Duration::ZERO)?;
        session.read_pose();
        Ok(session)
    }
    pub fn snapshot(&self) -> &AnimationGraphPreviewSnapshot {
        &self.out
    }
    pub fn play(&mut self) {
        self.out.playing = true;
    }
    pub fn pause(&mut self) {
        self.out.playing = false;
    }
    pub fn advance(&mut self, delta: Duration) -> Result<(), Error> {
        if self.out.playing {
            self.scrub(self.out.playhead.saturating_add(delta))?
        }
        Ok(())
    }
    pub fn step(&mut self) -> Result<(), Error> {
        self.scrub(self.out.playhead.saturating_add(self.rig.step))
    }
    /// Overrides take effect on the next tick. Rewinding keeps the input track, including
    /// one-shot triggers. Editing the same key replaces it without duplicating activations.
    pub fn set_parameter(&mut self, name: &str, value: AnimParam) -> Result<(), Error> {
        self.app
            .world_mut()
            .map_err(failed)?
            .get_mut::<AnimationGraphPlayer>(self.owner)
            .unwrap()
            .set_parameter(name, value)?;
        self.inputs
            .entry(self.out.playhead)
            .or_default()
            .insert(name.to_owned(), value);
        self.out.parameters.insert(name.to_owned(), Some(value));
        self.partial = None;
        Ok(())
    }
    pub fn select_bone(&mut self, id: Option<EntityUuid>) -> Result<(), Error> {
        if id.is_some_and(|i| !self.bones.contains_key(&i)) {
            return Err(InvalidGraph("unknown preview bone"));
        }
        self.out.selected_bone = id;
        self.read_pose();
        Ok(())
    }
    /// Replay on the same fixed grid regardless of frame rate. A seek is bounded to
    /// one million steps, including the trajectory kept for inspection.
    pub fn scrub(&mut self, target: Duration) -> Result<(), Error> {
        if target.as_nanos() / self.rig.step.as_nanos() > 1_000_000 {
            return Err(InvalidGraph("preview exceeds one million fixed steps"));
        }
        let before = self.out.playhead;
        if let Err(error) = self.seek(target) {
            self.partial = None;
            self.initial
                .restore(&mut self.app, self.owner, &mut self.out)?;
            self.tick(Duration::ZERO)?;
            self.seek(before)?;
            self.read_pose();
            return Err(error);
        }
        Ok(())
    }
    fn seek(&mut self, target: Duration) -> Result<(), Error> {
        if target == self.out.playhead {
            return Ok(());
        }
        let step = self.rig.step.as_nanos();
        if target < self.out.playhead {
            self.partial = None;
            self.initial
                .restore(&mut self.app, self.owner, &mut self.out)?;
            self.tick(Duration::ZERO)?;
        } else if let Some(checkpoint) = self.partial.take() {
            checkpoint.restore(&mut self.app, self.owner, &mut self.out)?;
        }
        while self.out.playhead < target {
            let now = self.out.playhead;
            let next_input = self
                .inputs
                .range((std::ops::Bound::Excluded(now), std::ops::Bound::Unbounded))
                .next()
                .map_or(Duration::MAX, |(&t, _)| t);
            let remainder = now.as_nanos() % step;
            let grid = now.saturating_add(
                self.rig.step
                    - Duration::new(
                        (remainder / 1_000_000_000) as u64,
                        (remainder % 1_000_000_000) as u32,
                    ),
            );
            let next = grid.min(next_input);
            if target < next {
                self.partial = Some(Checkpoint::capture(
                    &self.app,
                    self.owner,
                    &self.bones,
                    &self.out,
                ));
            }
            self.tick(next.min(target) - now)?;
        }
        self.read_pose();
        Ok(())
    }
    fn tick(&mut self, dt: Duration) -> Result<(), Error> {
        let world = self.app.world_mut().map_err(failed)?;
        preview_tick(
            world,
            self.owner,
            &mut self.scratch,
            dt,
            &self.ids,
            &mut self.out,
            &self.rig.controller,
        )?;
        let time = self.out.playhead + dt;
        self.out.playhead = time;
        if let Some(inputs) = self.inputs.get(&time) {
            let mut player = world.get_mut::<AnimationGraphPlayer>(self.owner).unwrap();
            for (name, &v) in inputs {
                player.set_parameter(name, v)?;
                self.out.parameters.insert(name.clone(), Some(v));
            }
        }
        Ok(())
    }
    fn read_pose(&mut self) {
        let world = self.app.world();
        let local = |e| *world.get::<Transform>(e).unwrap();
        let motion = self.out.motion;
        let owner = Transform::from_translation(motion.cumulative_applied)
            .with_rotation(motion.orientation)
            .affine()
            * local(self.owner).affine();
        let pose = |id: EntityUuid| {
            let bone = local(self.bones[&id]);
            let mut transform = bone.affine();
            let mut parent = self.rig.bones[&id].parent;
            while let Some(p) = parent {
                transform = local(self.bones[&p]).affine() * transform;
                parent = self.rig.bones[&p].parent;
            }
            PreviewPose {
                local: bone,
                world: owner * transform,
                local_render_order_2d: world.get::<RenderOrder2d>(self.bones[&id]).copied(),
            }
        };
        self.out.bone_pose = self.out.selected_bone.map(pose);
        for (name, s) in &self.rig.sockets {
            self.out.sockets.insert(
                name.clone(),
                PreviewPose {
                    local: s.offset,
                    world: pose(s.bone).world * s.offset.affine(),
                    local_render_order_2d: None,
                },
            );
        }
    }
}
impl LiveGraphPreview for AnimationGraphPreviewSession {
    fn snapshot(&self) -> &AnimationGraphPreviewSnapshot {
        self.snapshot()
    }
    fn command(&mut self, command: PreviewCommand) -> Result<(), Error> {
        match command {
            PreviewCommand::Play => self.play(),
            PreviewCommand::Pause => self.pause(),
            PreviewCommand::Step => self.step()?,
            PreviewCommand::Advance(dt) => self.advance(dt)?,
            PreviewCommand::Scrub(t) => self.scrub(t)?,
            PreviewCommand::SelectBone(id) => self.select_bone(id)?,
            PreviewCommand::SetParameter(name, v) => self.set_parameter(&name, v)?,
        }
        Ok(())
    }
    fn replace_graph(&mut self, graph: &EditableAnimationGraph) -> Result<(), Error> {
        let mut next = Self::with_inputs(graph, self.rig.clone(), &self.inputs)?;
        next.scrub(self.out.playhead)?;
        next.select_bone(self.out.selected_bone)?;
        next.out.playing = self.out.playing;
        *self = next;
        Ok(())
    }
}

impl MotionSample {
    pub(in crate::graph) fn integrate(
        self,
        delta: crate::graph::RootMotionDelta,
        dt: Duration,
        controller: &PreviewController,
    ) -> Result<Self, Error> {
        let requested_delta = self.orientation * delta.translation;
        let applied_delta =
            controller(self.timestamp, dt, self.cumulative_applied, requested_delta);
        let motion = Self {
            timestamp: self.timestamp + dt,
            requested_delta,
            applied_delta,
            blocked_delta: requested_delta - applied_delta,
            cumulative_requested: self.cumulative_requested + requested_delta,
            cumulative_applied: self.cumulative_applied + applied_delta,
            orientation: (self.orientation * delta.rotation).normalize(),
        };
        if !motion.cumulative_applied.is_finite()
            || !motion.cumulative_requested.is_finite()
            || !motion.blocked_delta.is_finite()
            || !motion.orientation.is_finite()
        {
            return Err(Error::NonFiniteSample);
        }
        Ok(motion)
    }
}
