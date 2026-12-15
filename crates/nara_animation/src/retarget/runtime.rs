use std::{sync::Arc, time::Duration};

use crate::{AnimationPlayer, AnimationSet, SimClock, Tween3d, graph::AnimationGraphPlayer};
use crate::{MeshSkin3d, PoseEntity3d, retarget3d::RetargetFrame};
use nara_app::{
    App, CoreStage, FixedSimSet, FixedTime, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId, RealTime, VirtualTime,
};
use nara_asset::{AssetSlotRevision, Assets, Handle, model::SkeletonAsset};
use nara_ecs::{
    Component, DetectChanges, DetectChangesMut, Entity, IntoScheduleConfigs, Message, Mut,
    QueryState, Resource, SystemSet, World,
    bevy_ecs::{change_detection::Tick, entity::EntityHashMap},
};
use nara_scene::spatial::{SPATIAL_3D_PLUGIN_ID, SpatialSet, Transform3d};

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
/// fixed retargeting requires the detected players and `Tween3d`s on mapped joints to all use
/// the fixed clock. All other inputs default to the virtual clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Component)]
pub struct AnimationRetargetClock(pub SimClock);

// Playing clips use an explicit fixed clock. The clock owns the adjacent driver so a
// virtual or real driver on another entity is never rewound by the fixed timeline.
impl nara_app::FixedCheckpoint for AnimationRetargetClock {
    const KEY: &'static str = "nara.retarget-clock.v1";

    fn fixed(&self) -> bool {
        self.0 == SimClock::Fixed
    }

    fn capture_related(world: &World, owners: &[Entity]) -> nara_app::FixedRestore {
        let drivers = crate::checkpoint::save_components::<AnimationRetarget3d>(world, owners);
        let maps = crate::checkpoint::save_components::<AnimationRetargetMap>(world, owners);
        Box::new(move |world| {
            drivers(world);
            maps(world);
        })
    }

    fn related(&self, world: &World, owner: Entity, entities: &mut Vec<Entity>) {
        let Some(driver) = world.get::<AnimationRetarget3d>(owner) else {
            return;
        };
        let mut include = |entity| {
            entities.push(entity);
            let mut rigs = ModelRigs::default();
            rigs.prepare(world, entity);
            if let Some(rig) = Rig::resolve(world, &rigs, entity) {
                entities.extend_from_slice(rig.skin.joints());
            }
        };
        if let Some(target) = driver.target {
            if let Some(entity) = target.resolve(world, owner) {
                include(entity);
            }
        } else {
            include(owner);
        }
        if let AnimationRetargetSource::Live(source) = driver.source
            && let Some(entity) = source.resolve(world, owner)
        {
            include(entity);
        }
    }

    fn encode(&self, world: &World, owner: Entity, out: &mut nara_app::FixedBytes<'_>) {
        use nara_reflect::Schema;
        out.option(world.get::<AnimationRetarget3d>(owner), |out, driver| {
            out.option(driver.target, |out, target| {
                out.option(target.resolve(world, owner), |out, entity| {
                    out.entity(entity)
                });
            });
            let map = match driver.map_asset {
                Some(handle) => world.resource::<Assets<AnimationRetargetMap>>().get(handle),
                None => world.get::<AnimationRetargetMap>(owner),
            };
            out.option(map, |out, map| {
                out.bytes(&map.encode_postcard().expect("retarget map"))
            });
            let (clip, time) = match driver.source {
                AnimationRetargetSource::Live(source) => {
                    out.tag(0);
                    out.option(source.resolve(world, owner), |out, entity| {
                        out.entity(entity)
                    });
                    return;
                }
                AnimationRetargetSource::Clip { clip, time } => {
                    out.tag(1);
                    (clip, time)
                }
                AnimationRetargetSource::PlayingClip { clip, elapsed } => {
                    out.tag(2);
                    (clip, elapsed)
                }
            };
            out.duration(time);
            crate::checkpoint::asset(world, clip, out);
            out.option(
                world.resource::<Assets<SkeletalAnimationClip>>().get(clip),
                |out, asset| {
                    out.cached_asset_bytes(crate::checkpoint::key(world, clip), |out| {
                        out.bytes(
                            &asset
                                .clip()
                                .encode_cooked()
                                .expect("validated skeletal clip"),
                        );
                    });
                },
            );
        });
    }
}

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
                .requires_plugins(&[SPATIAL_3D_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.register_fixed_checkpoint::<AnimationRetargetClock>()?
            .init_resource::<Assets<AnimationRetargetMap>>()?
            .init_resource::<Assets<SkeletalAnimationClip>>()?
            .init_resource::<FrameJobs>()?
            .add_message::<AnimationRetargetBindFailed>()?
            .configure_sets(
                CoreStage::FixedUpdate,
                AnimationRetargetSet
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
                    .before(SpatialSet::PostUpdate)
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
    writes: Vec<(Entity, Transform3d)>,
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
    frame
        .bindings
        .retain(|&owner, _| world.get::<AnimationRetarget3d>(owner).is_some());
    for (owner, driver) in drivers.iter(world) {
        let Some(input) = JobInput::resolve(world, owner, driver, &mut frame.rigs) else {
            continue;
        };
        let runtime = input.bind(owner, &mut frame.bindings, &mut frame.failures);
        let Ok(binding) = &runtime.binding else {
            continue;
        };
        if input.clock(world, owner, binding) == clock {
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
            if let Some(mut local) = world.get_mut::<Transform3d>(entity) {
                local.set_if_neq(pose);
            }
        }
    }
    for failure in frame.failures.drain(..) {
        world.write_message(failure);
    }
}

struct JobInput<'a> {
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
        let (map, map_revision) = match driver.map_asset {
            Some(handle) => {
                let assets = world.resource::<Assets<AnimationRetargetMap>>();
                (
                    assets.get(handle)?,
                    MapRevision::Shared(assets.slot_revision(handle)),
                )
            }
            None => {
                let map = world
                    .get_entity(owner)
                    .ok()?
                    .get_ref::<AnimationRetargetMap>()?;
                let revision = MapRevision::Inline(map.last_changed());
                (map.into_inner(), revision)
            }
        };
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
                SourcePose::Clip(clip, clip.clip().sample_time(elapsed))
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

    fn clock(&self, world: &World, owner: Entity, binding: &BoundAnimationRetargetMap) -> SimClock {
        if let Some(clock) = world.get::<AnimationRetargetClock>(owner) {
            return clock.0;
        }
        let SourcePose::Live(entity, rig) = &self.source else {
            return SimClock::Virtual;
        };
        if let Some(clock) =
            player_clock(world, *entity).or_else(|| player_clock(world, rig.model_root?))
        {
            return clock;
        }
        let mut clocks = binding.bones().iter().flat_map(|bone| {
            let joint = rig.skin.joints()[bone.source_joint()];
            [
                world
                    .get::<AnimationGraphPlayer>(joint)
                    .map(|player| player.clock),
                world
                    .get::<AnimationPlayer>(joint)
                    .map(|player| player.clock),
                world.get::<Tween3d>(joint).map(|tween| tween.clock),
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
        for bone in binding.bones() {
            let (animated, source_frame) =
                self.source
                    .sample(world, bone.source_joint(), &mut job.reads)?;
            let target = bone.target_joint();
            let entity = self.target.skin.joints()[target];
            let base = *world.get::<Transform3d>(entity)?;
            let target_frame = self.target.relay_frame(world, target, &mut job.reads)?;
            let local = bone.retarget_local(animated, source_frame, base, target_frame)?;
            job.writes.push((entity, local));
        }
        Some(())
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

    fn sample(
        &self,
        world: &World,
        index: usize,
        reads: &mut Vec<Entity>,
    ) -> Option<(Transform3d, RetargetFrame)> {
        match self {
            Self::Live(_, rig) => {
                let entity = rig.skin.joints()[index];
                reads.push(entity);
                let local = *world.get::<Transform3d>(entity)?;
                let relay = rig.relay_frame(world, index, reads)?;
                Some((local, relay))
            }
            Self::Clip(clip, time) => {
                Some((clip.sample_joint(index, *time)?, RetargetFrame::IDENTITY))
            }
        }
    }
}
