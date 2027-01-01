use std::{sync::Arc, time::Duration};

use crate::{AnimationPlayer, AnimationSet, SimClock, Tween3d, graph::AnimationGraphPlayer};
use crate::{MeshSkin3d, PoseEntity3d, retarget3d::RetargetFrame};
use nara_app::{
    App, CoreStage, FixedSimSet, FixedTime, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId, RealTime, VirtualTime,
};
use nara_asset::{AssetSlotRevision, Assets, Handle, model::SkeletonAsset};
use nara_ecs::{
    Component, DetectChanges, DetectChangesMut, Disabled, Entity, IntoScheduleConfigs, Message,
    Mut, QueryState, Resource, SystemSet, World,
    bevy_ecs::{change_detection::Tick, entity::EntityHashMap},
};
use nara_scene::spatial::{SPATIAL_PLUGIN_ID, SpatialFixedSet, SpatialRestoreSet, Transform};

use crate::pose::PosePostProcessSet;

use super::{
    AnimationRetargetError, AnimationRetargetMap, BoundAnimationRetargetMap, SkeletalAnimationClip,
    rig::{ModelRigs, Rig},
};

/// The input pose for a retarget driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnimationRetargetSource {
    /// A live `MeshSkin3d` or a model instance with one or more skin palettes.
    Live(PoseEntity3d),
    /// Sample a resident skeletal clip at the supplied clip-local time. The caller owns the clock.
    Clip {
        clip: Handle<SkeletalAnimationClip>,
        time: Duration,
    },
    /// Advances on the driver's clock and follows the clip's playback mode. Set `elapsed` to
    /// seek or restart playback. Begins advancing on the first scheduled update.
    PlayingClip {
        clip: Handle<SkeletalAnimationClip>,
        elapsed: Duration,
    },
}

/// Drives target joints from an independent animation pose. A driver on a model instance uses
/// the union of its skin palettes, identifying shared joints by entity. Use a single skin as the
/// target to restrict the driver to that palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Component)]
pub struct AnimationRetarget3d {
    pub source: AnimationRetargetSource,
    pub target: Option<PoseEntity3d>,
    /// Selects a shared map. When absent, the driver entity must carry an inline map.
    pub map_asset: Option<Handle<AnimationRetargetMap>>,
}

impl AnimationRetarget3d {
    #[must_use]
    pub fn with_target(mut self, target: impl Into<PoseEntity3d>) -> Self {
        self.target = Some(target.into());
        self
    }

    #[must_use]
    pub const fn with_map(mut self, map: Handle<AnimationRetargetMap>) -> Self {
        self.map_asset = Some(map);
        self
    }
    #[must_use]
    pub fn new(source: impl Into<PoseEntity3d>) -> Self {
        Self {
            source: AnimationRetargetSource::Live(source.into()),
            target: None,
            map_asset: None,
        }
    }

    /// Plays a resident skeletal clip from the beginning on the virtual clock by default.
    #[must_use]
    pub const fn play_clip(clip: Handle<SkeletalAnimationClip>) -> Self {
        Self {
            source: AnimationRetargetSource::PlayingClip {
                clip,
                elapsed: Duration::ZERO,
            },
            target: None,
            map_asset: None,
        }
    }
}

/// Optionally selects a clock on the driver, including caller-timed clips and custom live inputs.
/// Live rigs follow the source entity's player or its owning model's player. If neither exists,
/// fixed retargeting requires the detected players and `Tween3d`s on mapped source joints and
/// the tweens on mapped target joints to all use the fixed clock. Other inputs default to the
/// virtual clock when no clock is inferred.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Component)]
pub struct AnimationRetargetClock(pub SimClock);

/// Reported once per driver and input version when the map cannot bind to the two skeletons.
#[derive(Debug, Message)]
pub struct AnimationRetargetBindFailed {
    pub driver: Entity,
    pub error: AnimationRetargetError,
}

/// Copies fixed-clock locals after fixed animation and virtual-clock locals in `PostUpdate`.
/// Both passes run before their spatial propagation pass.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, SystemSet)]
pub struct AnimationRetargetSet;

pub const ANIMATION_RETARGET_PLUGIN_ID: PluginId =
    PluginId::new("nara.gameplay.animation-retarget");

/// Installs retargeting after property animation and before `PosePostProcessSet::Prepare`.
/// An incomplete binding skips the frame. Jobs sharing an output joint, or reading live
/// joints written by another job or themselves, are skipped to prevent retarget feedback.
#[derive(Clone, Copy, Debug, Default)]
pub struct AnimationRetargetPlugin;

impl Plugin for AnimationRetargetPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(ANIMATION_RETARGET_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable)
                .requires_plugins(&[SPATIAL_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.register_fixed_checkpoint::<AnimationRetargetClock>()?
            .register_fixed_checkpoint::<AnimationRetarget3d>()?
            .init_resource::<Assets<AnimationRetargetMap>>()?
            .init_resource::<Assets<SkeletalAnimationClip>>()?
            .init_resource::<FrameJobs>()?
            .add_message::<AnimationRetargetBindFailed>()?
            .configure_sets(
                CoreStage::FixedUpdate,
                AnimationRetargetSet
                    .in_set(SpatialFixedSet::AnimationRetarget)
                    .in_set(FixedSimSet::AnimationSample)
                    .after(AnimationSet::Fixed),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                apply_fixed_retarget.in_set(AnimationRetargetSet),
            )?
            .configure_sets(
                CoreStage::PostUpdate,
                AnimationRetargetSet
                    .in_set(SpatialRestoreSet::Retarget)
                    .before(PosePostProcessSet::Prepare),
            )?
            .add_systems(
                CoreStage::PostUpdate,
                apply_frame_retarget.in_set(AnimationRetargetSet),
            )?;
        self.finish(app)
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        nara_scene::register_builtin_scene_component::<AnimationRetargetMap>(app).map_err(|error| {
            PluginError::SetupFailed {
                plugin: ANIMATION_RETARGET_PLUGIN_ID,
                message: error.to_string(),
            }
        })
    }
}

type Drivers = QueryState<(Entity, &'static AnimationRetarget3d)>;
type ClipDrivers = QueryState<(
    &'static mut AnimationRetarget3d,
    Option<&'static AnimationRetargetClock>,
)>;

#[derive(Default, Resource)]
struct FrameJobs {
    bindings: EntityHashMap<RuntimeBinding>,
    rigs: ModelRigs,
    ready: Vec<Entity>,
    // True means exactly one job has claimed this joint.
    writers: EntityHashMap<bool>,
    failures: Vec<AnimationRetargetBindFailed>,
}

struct RuntimeBinding {
    map_revision: MapRevision,
    source: RetainedSkeleton,
    target: MeshSkin3d,
    binding: Result<BoundAnimationRetargetMap, AnimationRetargetError>,
    job: StagedJob,
}

#[derive(Clone, PartialEq, Eq)]
enum MapRevision {
    Inline(Tick),
    Shared(AssetSlotRevision),
}

enum RetainedSkeleton {
    Skin(MeshSkin3d),
    Clip(Arc<SkeletonAsset>),
}

impl RetainedSkeleton {
    fn skeleton(&self) -> &SkeletonAsset {
        match self {
            Self::Skin(skin) => skin.skeleton(),
            Self::Clip(skeleton) => skeleton,
        }
    }
}

#[derive(Default)]
struct StagedJob {
    reads: Vec<Entity>,
    writes: Vec<(Entity, Transform)>,
    src_models: Vec<nara_core::Mat3>,
    src_locals: Vec<Option<(Transform, RetargetFrame)>>,
    tgt_models: Vec<nara_core::Mat3>,
    tgt_locals: Vec<Option<(Transform, RetargetFrame)>>,
    tgt_mapped_rule: Vec<Option<usize>>,
}

fn apply_fixed_retarget(world: &mut World, drivers: &mut Drivers, clips: &mut ClipDrivers) {
    let delta = world.resource::<FixedTime>().delta();
    advance_clips(world, clips, SimClock::Fixed, delta);
    apply_retarget(world, drivers, SimClock::Fixed);
}

fn apply_frame_retarget(world: &mut World, drivers: &mut Drivers, clips: &mut ClipDrivers) {
    let real_delta = world.resource::<RealTime>().delta;
    let delta = world.resource::<VirtualTime>().delta;
    advance_clips(world, clips, SimClock::Real, real_delta);
    advance_clips(world, clips, SimClock::Virtual, delta);
    apply_retarget(world, drivers, SimClock::Real);
    apply_retarget(world, drivers, SimClock::Virtual);
}

fn advance_clips(world: &mut World, clips: &mut ClipDrivers, clock: SimClock, delta: Duration) {
    if delta.is_zero() {
        return;
    }
    for (mut driver, selected) in clips.iter_mut(world) {
        if selected.map_or(SimClock::Virtual, |clock| clock.0) == clock
            && let AnimationRetargetSource::PlayingClip { clip, elapsed } = driver.source
        {
            let next = elapsed.saturating_add(delta);
            if next != elapsed {
                driver.source = AnimationRetargetSource::PlayingClip {
                    clip,
                    elapsed: next,
                };
            }
        }
    }
}

fn apply_retarget(world: &mut World, drivers: &mut Drivers, clock: SimClock) {
    world.resource_scope(|world, mut frame: Mut<FrameJobs>| {
        apply_jobs(world, drivers, &mut frame, clock);
    });
}

fn apply_jobs(world: &mut World, drivers: &mut Drivers, frame: &mut FrameJobs, clock: SimClock) {
    frame.writers.clear();
    frame.rigs.begin();
    frame.bindings.retain(|&owner, _| {
        world.get::<AnimationRetarget3d>(owner).is_some() && world.get::<Disabled>(owner).is_none()
    });
    for (owner, driver) in drivers.iter(world) {
        let Some(input) = JobInput::resolve(world, owner, driver, &mut frame.rigs) else {
            continue;
        };
        let runtime = input.bind(owner, &mut frame.bindings, &mut frame.failures);
        let Ok(binding) = &runtime.binding else {
            continue;
        };
        if effective_clock(world, owner, Some((&input, binding))) == clock {
            if input.stage(world, binding, &mut runtime.job).is_none() {
                continue;
            }
            frame.ready.push(owner);
        }
        // All bound drivers claim their writes across both clocks. Only this pass samples poses.
        for bone in binding.bones() {
            frame
                .writers
                .entry(input.target.skin.joints()[bone.target_joint()])
                .and_modify(|unique| *unique = false)
                .or_insert(true);
        }
    }
    frame.rigs.finish();

    for owner in frame.ready.drain(..) {
        let job = &frame.bindings[&owner].job;
        if job
            .reads
            .iter()
            .any(|joint| frame.writers.contains_key(joint))
            || job
                .writes
                .iter()
                .any(|(joint, _)| frame.writers.get(joint) != Some(&true))
        {
            continue;
        }
        for &(entity, pose) in &job.writes {
            if let Some(mut local) = world.get_mut::<Transform>(entity) {
                local.set_if_neq(pose);
            }
        }
    }
    for failure in frame.failures.drain(..) {
        world.write_message(failure);
    }
}

pub(super) struct JobInput<'a> {
    map: &'a AnimationRetargetMap,
    map_revision: MapRevision,
    source: SourcePose<'a>,
    target: Rig<'a>,
}

impl<'a> JobInput<'a> {
    fn resolve(
        world: &'a World,
        owner: Entity,
        driver: &AnimationRetarget3d,
        rigs: &'a mut ModelRigs,
    ) -> Option<Self> {
        let (map, map_revision) = driver.resolve_map(world, owner)?;
        let target_entity = match driver.target {
            Some(target) => target.resolve(world, owner)?,
            None => owner,
        };
        rigs.prepare(world, target_entity);
        let source = match driver.source {
            AnimationRetargetSource::Live(entity) => {
                let entity = entity.resolve(world, owner)?;
                rigs.prepare(world, entity);
                SourcePose::Live(entity, Rig::resolve(world, rigs, entity)?)
            }
            AnimationRetargetSource::Clip { clip, time } => SourcePose::Clip(
                world
                    .resource::<Assets<SkeletalAnimationClip>>()
                    .get(clip)?,
                time,
            ),
            AnimationRetargetSource::PlayingClip { clip, elapsed } => {
                let clip = world
                    .resource::<Assets<SkeletalAnimationClip>>()
                    .get(clip)?;
                SourcePose::Clip(clip, clip.sample_time(elapsed))
            }
        };
        let target = Rig::resolve(world, rigs, target_entity)?;
        Some(Self {
            map,
            map_revision,
            source,
            target,
        })
    }

    fn bind<'b>(
        &self,
        owner: Entity,
        bindings: &'b mut EntityHashMap<RuntimeBinding>,
        failures: &mut Vec<AnimationRetargetBindFailed>,
    ) -> &'b mut RuntimeBinding {
        let mut bind = || {
            let binding = self
                .map
                .bind(self.source.skeleton(), self.target.skin.skeleton());
            if let Err(error) = &binding {
                failures.push(AnimationRetargetBindFailed {
                    driver: owner,
                    error: error.clone(),
                });
            }
            let source = match &self.source {
                SourcePose::Live(_, rig) => RetainedSkeleton::Skin(rig.skin.clone()),
                SourcePose::Clip(clip, _) => RetainedSkeleton::Clip(Arc::clone(&clip.skeleton)),
            };
            RuntimeBinding {
                map_revision: self.map_revision.clone(),
                source,
                target: self.target.skin.clone(),
                binding,
                job: StagedJob::default(),
            }
        };
        bindings
            .entry(owner)
            .and_modify(|cached| {
                if cached.map_revision != self.map_revision
                    || !std::ptr::eq(cached.source.skeleton(), self.source.skeleton())
                    || !std::ptr::eq(cached.target.skeleton(), self.target.skin.skeleton())
                {
                    *cached = bind();
                }
            })
            .or_insert_with(bind)
    }

    fn inferred_clock(&self, world: &World, binding: &BoundAnimationRetargetMap) -> SimClock {
        let SourcePose::Live(entity, rig) = &self.source else {
            return SimClock::Virtual;
        };
        if let Some(clock) =
            player_clock(world, *entity).or_else(|| player_clock(world, rig.model_root?))
        {
            return clock;
        }
        let mut clocks = binding.bones().iter().flat_map(|bone| {
            let source = rig.skin.joints()[bone.source_joint()];
            let target = self.target.skin.joints()[bone.target_joint()];
            [
                world
                    .get::<AnimationGraphPlayer>(source)
                    .map(|player| player.clock),
                world
                    .get::<AnimationPlayer>(source)
                    .map(|player| player.clock),
                world.get::<Tween3d>(source).map(|tween| tween.run_clock()),
                world.get::<Tween3d>(target).map(|tween| tween.run_clock()),
            ]
            .into_iter()
            .flatten()
        });
        if let Some(first) = clocks.next()
            && clocks.all(|clock| clock == first)
        {
            first
        } else {
            SimClock::Virtual
        }
    }

    fn stage(
        &self,
        world: &World,
        binding: &BoundAnimationRetargetMap,
        job: &mut StagedJob,
    ) -> Option<()> {
        job.reads.clear();
        job.writes.clear();
        let src_skel = binding.source_skeleton();
        let tgt_skel = binding.target_skeleton();
        let src_remap = binding.source_remap();
        let tgt_remap = binding.target_remap();
        let src_required = binding.source_required();
        let tgt_required = binding.target_required();
        let src_len = src_skel.len();
        let tgt_len = tgt_skel.len();

        job.src_locals.clear();
        job.src_locals.resize(src_len, None);
        job.src_models.clear();
        job.src_models.resize(src_len, nara_core::Mat3::IDENTITY);
        job.tgt_locals.clear();
        job.tgt_locals.resize(tgt_len, None);
        job.tgt_models.clear();
        job.tgt_models.resize(tgt_len, nara_core::Mat3::IDENTITY);
        job.tgt_mapped_rule.clear();
        job.tgt_mapped_rule.resize(tgt_len, None);

        for (rule_idx, bone) in binding.bones().iter().enumerate() {
            job.tgt_mapped_rule[bone.target_bone_id().index()] = Some(rule_idx);
        }

        // Parse any PCLIP view ONCE across the whole retarget job instead of per-bone.
        let clip_sampler = match &self.source {
            SourcePose::Clip(clip, time) => Some(clip.sampler(*time)),
            SourcePose::Live(_, _) => None,
        };

        // 1) Gather all required source joints (including unmapped animated ancestors) in DFS order
        //    and compute live model-space linear matrices matching batch `retarget_pose`.
        for dfs in 0..src_len {
            let palette_idx = src_remap.new_to_old[dfs] as usize;
            if !src_required.get(palette_idx).copied().unwrap_or(false) {
                continue;
            }
            let (local, relay) = match (&self.source, &clip_sampler) {
                (SourcePose::Live(_, rig), _) => {
                    let entity = rig.skin.joints()[palette_idx];
                    job.reads.push(entity);
                    let local = *world.get::<Transform>(entity)?;
                    let relay = rig.relay_frame(world, palette_idx, &mut job.reads)?;
                    (local, relay)
                }
                (SourcePose::Clip(_, _), Some(sampler)) => {
                    (sampler.sample_joint(palette_idx)?, RetargetFrame::IDENTITY)
                }
                _ => return None,
            };
            if !crate::retarget3d::transform_is_finite(local) {
                return None;
            }
            let parent_mat = src_skel
                .parent(afterpose::BoneId(dfs as u16))
                .map_or(nara_core::Mat3::IDENTITY, |p| job.src_models[p.index()]);
            let rest_scale = src_skel.rest_local(afterpose::BoneId(dfs as u16)).scale;
            let eff_scale = if local.scale.abs().min_element() == 0.0 {
                rest_scale
            } else {
                local.scale
            };
            let local_mat = nara_core::Mat3::from_quat(local.orientation())
                * nara_core::Mat3::from_diagonal(eff_scale);
            let model_mat = parent_mat * nara_core::Mat3::from(relay.affine.matrix3) * local_mat;
            if !model_mat.is_finite() {
                return None;
            }
            job.src_locals[dfs] = Some((local, relay));
            job.src_models[dfs] = model_mat;
        }

        // 2) Walk required target joints in DFS parent-before-child order so mapped children see
        //    both live unmapped target ancestors AND freshly retargeted mapped target parents.
        for dfs in 0..tgt_len {
            let palette_idx = tgt_remap.new_to_old[dfs] as usize;
            if !tgt_required.get(palette_idx).copied().unwrap_or(false) {
                continue;
            }
            let entity = self.target.skin.joints()[palette_idx];
            let base = *world.get::<Transform>(entity)?;
            if !crate::retarget3d::transform_is_finite(base) {
                return None;
            }
            let target_frame = self
                .target
                .relay_frame(world, palette_idx, &mut job.reads)?;
            let tgt_parent_mat = tgt_skel
                .parent(afterpose::BoneId(dfs as u16))
                .map_or(nara_core::Mat3::IDENTITY, |p| job.tgt_models[p.index()]);

            let final_local = if let Some(rule_idx) = job.tgt_mapped_rule[dfs] {
                let bone = &binding.bones()[rule_idx];
                let src_dfs = bone.source_bone_id().index();
                let (animated, source_frame) = job.src_locals[src_dfs]?;
                let src_parent_mat = src_skel
                    .parent(bone.source_bone_id())
                    .map_or(nara_core::Mat3::IDENTITY, |p| job.src_models[p.index()]);
                let solved = bone.retarget_local_with_parents(
                    animated,
                    src_parent_mat,
                    source_frame,
                    base,
                    tgt_parent_mat,
                    target_frame,
                )?;
                job.writes.push((entity, solved));
                solved
            } else {
                base
            };

            let rest_scale = tgt_skel.rest_local(afterpose::BoneId(dfs as u16)).scale;
            let eff_scale = if final_local.scale.abs().min_element() == 0.0 {
                rest_scale
            } else {
                final_local.scale
            };
            let local_mat = nara_core::Mat3::from_quat(final_local.orientation())
                * nara_core::Mat3::from_diagonal(eff_scale);
            let model_mat =
                tgt_parent_mat * nara_core::Mat3::from(target_frame.affine.matrix3) * local_mat;
            if !model_mat.is_finite() {
                return None;
            }
            job.tgt_locals[dfs] = Some((final_local, target_frame));
            job.tgt_models[dfs] = model_mat;
        }
        Some(())
    }
}

impl AnimationRetarget3d {
    fn resolve_map(
        self,
        world: &World,
        owner: Entity,
    ) -> Option<(&AnimationRetargetMap, MapRevision)> {
        if let Some(handle) = self.map_asset {
            let assets = world.get_resource::<Assets<AnimationRetargetMap>>()?;
            return Some((
                assets.get(handle)?,
                MapRevision::Shared(assets.slot_revision(handle)),
            ));
        }
        let map = world
            .get_entity(owner)
            .ok()?
            .get_ref::<AnimationRetargetMap>()?;
        let revision = MapRevision::Inline(map.last_changed());
        Some((map.into_inner(), revision))
    }

    pub(super) fn map(self, world: &World, owner: Entity) -> Option<&AnimationRetargetMap> {
        self.resolve_map(world, owner).map(|(map, _)| map)
    }
}

/// A scheduled job can reuse its current binding. The checkpoint resolves the same inputs
/// from the world so it also works before the first scheduled tick.
pub(super) fn effective_clock(
    world: &World,
    owner: Entity,
    bound: Option<(&JobInput<'_>, &BoundAnimationRetargetMap)>,
) -> SimClock {
    if let Some(clock) = world.get::<AnimationRetargetClock>(owner) {
        return clock.0;
    }
    if let Some((input, binding)) = bound {
        return input.inferred_clock(world, binding);
    }
    let clock = || {
        let driver = world.get::<AnimationRetarget3d>(owner)?;
        if !matches!(driver.source, AnimationRetargetSource::Live(_)) {
            return None;
        }
        let mut rigs = ModelRigs::default();
        let input = JobInput::resolve(world, owner, driver, &mut rigs)?;
        let binding = input
            .map
            .bind(input.source.skeleton(), input.target.skin.skeleton())
            .ok()?;
        Some(input.inferred_clock(world, &binding))
    };
    clock().unwrap_or(SimClock::Virtual)
}

pub(super) fn invalidate_bindings(world: &mut World, entities: impl Iterator<Item = Entity>) {
    if let Some(mut frame) = world.get_resource_mut::<FrameJobs>() {
        for entity in entities {
            frame.bindings.remove(&entity);
        }
    }
}

fn player_clock(world: &World, entity: Entity) -> Option<SimClock> {
    world
        .get::<AnimationGraphPlayer>(entity)
        .map(|player| player.clock)
        .or_else(|| {
            world
                .get::<AnimationPlayer>(entity)
                .map(|player| player.clock)
        })
}

enum SourcePose<'a> {
    Live(Entity, Rig<'a>),
    Clip(&'a SkeletalAnimationClip, Duration),
}

impl SourcePose<'_> {
    fn skeleton(&self) -> &SkeletonAsset {
        match self {
            Self::Live(_, rig) => rig.skin.skeleton(),
            Self::Clip(clip, _) => clip.skeleton(),
        }
    }
}
