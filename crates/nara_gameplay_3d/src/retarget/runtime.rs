use std::{collections::BTreeSet, sync::Arc, time::Duration};

use nara_app::{
    App, CoreStage, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration, PluginError,
    PluginId,
};
use nara_asset::{AssetSlotRevision, Assets, Handle, model::SkeletonAsset};
use nara_ecs::{
    Component, DetectChanges, DetectChangesMut, Entity, IntoScheduleConfigs, Mut, QueryState,
    Resource, SystemSet, World,
    bevy_ecs::{self, change_detection::Tick, entity::EntityHashMap, message::Message},
};
use nara_render_data::{MeshSkin3d, ModelInstance3d, PoseEntity3d};
use nara_scene::{
    animation::{
        AnimationClock, AnimationPlayer, AnimationSet, Tween3d, graph::AnimationGraphPlayer,
    },
    spatial::{ChildOf, SPATIAL_3D_PLUGIN_ID, SpatialSet, Transform3d},
};

use crate::pose::PosePostProcessSet;

use super::{
    AnimationRetargetError, AnimationRetargetMap, BindFrame, BoundAnimationRetargetMap, JointAxes,
    SkeletalAnimationClip,
};

/// The input pose for a retarget driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnimationRetargetSource {
    /// A live `MeshSkin3d`, or a model instance with a single distinct palette.
    Live(PoseEntity3d),
    /// Sample a resident skeletal clip at the supplied clip-local time. The caller owns the clock.
    Clip {
        clip: Handle<SkeletalAnimationClip>,
        time: Duration,
    },
}

/// Drives a target skin from an independent animation pose.
/// Put it on the target skin/model entity, or supply an explicit target.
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
}

/// Optionally selects a clock on the driver, including caller-timed clips and custom live inputs.
/// Live rigs follow the source entity's player or its owning model's player. If neither exists,
/// fixed retargeting requires the detected players and `Tween3d`s on mapped joints to all use
/// the fixed clock. All other inputs default to the virtual clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Component)]
pub struct AnimationRetargetClock(pub AnimationClock);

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
        app.init_resource::<Assets<AnimationRetargetMap>>()?
            .init_resource::<Assets<SkeletalAnimationClip>>()?
            .init_resource::<FrameJobs>()?
            .add_message::<AnimationRetargetBindFailed>()?
            .configure_sets(
                CoreStage::FixedUpdate,
                AnimationRetargetSet
                    .in_set(FixedUpdateSet::Prepare)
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
                apply_virtual_retarget.in_set(AnimationRetargetSet),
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

#[derive(Default, Resource)]
struct FrameJobs {
    bindings: EntityHashMap<RuntimeBinding>,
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

fn apply_fixed_retarget(world: &mut World, drivers: &mut Drivers) {
    apply_retarget(world, drivers, AnimationClock::Fixed);
}

fn apply_virtual_retarget(world: &mut World, drivers: &mut Drivers) {
    apply_retarget(world, drivers, AnimationClock::Virtual);
}

fn apply_retarget(world: &mut World, drivers: &mut Drivers, clock: AnimationClock) {
    world.resource_scope(|world, mut frame: Mut<FrameJobs>| {
        apply_jobs(world, drivers, &mut frame, clock);
    });
}

fn apply_jobs(
    world: &mut World,
    drivers: &mut Drivers,
    frame: &mut FrameJobs,
    clock: AnimationClock,
) {
    frame.writers.clear();
    frame
        .bindings
        .retain(|&owner, _| world.get::<AnimationRetarget3d>(owner).is_some());
    for (owner, driver) in drivers.iter(world) {
        let Some(input) = JobInput::resolve(world, owner, driver) else {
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
        for rule in &binding.rules {
            frame
                .writers
                .entry(input.target.skin.joints()[rule.target])
                .and_modify(|unique| *unique = false)
                .or_insert(true);
        }
    }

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
    fn resolve(world: &'a World, owner: Entity, driver: &AnimationRetarget3d) -> Option<Self> {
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
        let target = Rig::resolve(world, target_entity)?;
        let source = match driver.source {
            AnimationRetargetSource::Live(entity) => {
                let entity = entity.resolve(world, owner)?;
                SourcePose::Live(entity, Rig::resolve(world, entity)?)
            }
            AnimationRetargetSource::Clip { clip, time } => SourcePose::Clip(
                world
                    .resource::<Assets<SkeletalAnimationClip>>()
                    .get(clip)?,
                time,
            ),
        };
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

    fn clock(
        &self,
        world: &World,
        owner: Entity,
        binding: &BoundAnimationRetargetMap,
    ) -> AnimationClock {
        if let Some(clock) = world.get::<AnimationRetargetClock>(owner) {
            return clock.0;
        }
        let SourcePose::Live(entity, rig) = &self.source else {
            return AnimationClock::Virtual;
        };
        if let Some(clock) =
            player_clock(world, *entity).or_else(|| player_clock(world, rig.model_root?))
        {
            return clock;
        }
        let mut clocks = binding.rules.iter().filter_map(|rule| {
            let joint = rig.skin.joints()[rule.source];
            player_clock(world, joint)
                .or_else(|| world.get::<Tween3d>(joint).map(|tween| tween.clock))
        });
        if clocks.next() == Some(AnimationClock::Fixed)
            && clocks.all(|clock| clock == AnimationClock::Fixed)
        {
            AnimationClock::Fixed
        } else {
            AnimationClock::Virtual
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
        for &rule in &binding.rules {
            let (animated, source_relay) =
                self.source.sample(world, rule.source, &mut job.reads)?;
            let sample = rule.sample(animated, source_relay).ok()?;
            let entity = self.target.skin.joints()[rule.target];
            let base = *world.get::<Transform3d>(entity)?;
            let relay = self
                .target
                .relay_frame(world, rule.target, &mut job.reads)?;
            let rotation = relay
                .axes
                .inverse()
                .compose(sample.axes)
                .rotation_for_scale(base.scale);
            let mut local = base.with_rotation(rotation);
            if let Some(translation) = sample.translation {
                let relay = relay.affine.as_daffine3();
                if relay.matrix3.determinant() == 0.0 {
                    return None;
                }
                local.translation = relay
                    .inverse()
                    .transform_point3(translation.as_dvec3())
                    .as_vec3();
            }
            if !local.affine().is_finite() {
                return None;
            }
            job.writes.push((entity, local));
        }
        Some(())
    }
}

fn player_clock(world: &World, entity: Entity) -> Option<AnimationClock> {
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
    ) -> Option<(Transform3d, BindFrame)> {
        match self {
            Self::Live(_, rig) => {
                let entity = rig.skin.joints()[index];
                reads.push(entity);
                let local = *world.get::<Transform3d>(entity)?;
                let relay = rig.relay_frame(world, index, reads)?;
                Some((local, relay))
            }
            Self::Clip(clip, time) => Some((clip.sample_joint(index, *time)?, BindFrame::IDENTITY)),
        }
    }
}

struct Rig<'a> {
    skin: &'a MeshSkin3d,
    model_root: Option<Entity>,
}

impl<'a> Rig<'a> {
    fn resolve(world: &'a World, entity: Entity) -> Option<Self> {
        if let Some(skin) = world.get::<MeshSkin3d>(entity) {
            return Some(Self {
                skin,
                model_root: owning_model(world, entity),
            });
        }
        let model = world.get::<ModelInstance3d>(entity)?;
        let mut skins = model
            .skin_entities()
            .filter_map(|entity| world.get::<MeshSkin3d>(entity));
        let skin = skins.next()?;
        skins
            .all(|other| {
                skin.joints() == other.joints()
                    && (std::ptr::eq(skin.skeleton(), other.skeleton())
                        || skin.skeleton() == other.skeleton())
            })
            .then_some(Self {
                skin,
                model_root: Some(entity),
            })
    }

    fn relay_frame(
        &self,
        world: &World,
        index: usize,
        reads: &mut Vec<Entity>,
    ) -> Option<BindFrame> {
        let binding = &self.skin.skeleton().joints()[index];
        let parent = binding
            .parent
            .map(|parent| self.skin.joints()[parent as usize])
            .or(self.model_root);
        let mut frame = BindFrame::IDENTITY;
        let Some(parent) = parent else {
            return Some(frame);
        };
        let joint = self.skin.joints()[index];
        let start = reads.len();
        let mut cursor = world.get::<ChildOf>(joint)?.parent();
        while cursor != parent {
            if cursor == joint || reads[start..].contains(&cursor) {
                return None;
            }
            reads.push(cursor);
            if let Some(local) = world.get::<Transform3d>(cursor) {
                frame = BindFrame {
                    affine: local.affine(),
                    axes: JointAxes::from_local(*local),
                }
                .compose(frame);
                if !frame.affine.is_finite() || !local.rotation.is_finite() {
                    return None;
                }
            }
            cursor = world.get::<ChildOf>(cursor)?.parent();
        }
        Some(frame)
    }
}

fn owning_model(world: &World, skin: Entity) -> Option<Entity> {
    let mut cursor = Some(skin);
    let mut visited = BTreeSet::new();
    while let Some(entity) = cursor {
        if !visited.insert(entity) {
            return None;
        }
        if let Some(model) = world.get::<ModelInstance3d>(entity)
            && model.skin_entities().any(|owned| owned == skin)
        {
            return Some(entity);
        }
        cursor = world.get::<ChildOf>(entity).map(ChildOf::parent);
    }
    None
}
