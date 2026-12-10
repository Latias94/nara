use std::{collections::BTreeSet, sync::Arc, time::Duration};

use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_asset::{Assets, Handle, model::SkeletonAsset};
use nara_ecs::{
    Component, DetectChangesMut, Entity, IntoScheduleConfigs, Local, QueryState, SystemSet, World,
    bevy_ecs::entity::EntityHashMap,
};
use nara_render_data::{MeshSkin3d, ModelInstance3d, PoseEntity3d};
use nara_scene::spatial::{ChildOf, SPATIAL_3D_PLUGIN_ID, SpatialSet, Transform3d};

use crate::pose::PosePostProcessSet;

use super::{AnimationRetargetMap, BindFrame, BoundAnimationRetargetMap, SkeletalAnimationClip};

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

/// Copies retargeted locals in `PostUpdate`, before spatial propagation and pose constraints.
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
            .configure_sets(
                CoreStage::PostUpdate,
                AnimationRetargetSet
                    .before(SpatialSet::PostUpdate)
                    .before(PosePostProcessSet::Prepare),
            )?
            .add_systems(
                CoreStage::PostUpdate,
                apply_retarget.in_set(AnimationRetargetSet),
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

#[derive(Default)]
struct FrameJobs {
    bindings: EntityHashMap<RuntimeBinding>,
    ready: Vec<Entity>,
    // True means exactly one job has claimed this joint.
    writers: EntityHashMap<bool>,
}

struct RuntimeBinding {
    map: AnimationRetargetMap,
    source: RetainedSkeleton,
    target: MeshSkin3d,
    binding: BoundAnimationRetargetMap,
    job: StagedJob,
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

fn apply_retarget(world: &mut World, drivers: &mut Drivers, mut frame: Local<FrameJobs>) {
    let frame = &mut *frame;
    frame.writers.clear();
    frame
        .bindings
        .retain(|&owner, _| drivers.get(world, owner).is_ok());
    for (owner, driver) in drivers.iter(world) {
        let Some(job) = stage_job(world, owner, driver, &mut frame.bindings) else {
            frame.bindings.remove(&owner);
            continue;
        };
        for &(joint, _) in &job.writes {
            frame
                .writers
                .entry(joint)
                .and_modify(|unique| *unique = false)
                .or_insert(true);
        }
        frame.ready.push(owner);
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
}

fn stage_job<'a>(
    world: &World,
    owner: Entity,
    driver: &AnimationRetarget3d,
    bindings: &'a mut EntityHashMap<RuntimeBinding>,
) -> Option<&'a StagedJob> {
    let map = match driver.map_asset {
        Some(handle) => world
            .resource::<Assets<AnimationRetargetMap>>()
            .get(handle)?,
        None => world.get::<AnimationRetargetMap>(owner)?,
    };
    let target_entity = match driver.target {
        Some(target) => target.resolve(world, owner)?,
        None => owner,
    };
    let target = Rig::resolve(world, target_entity)?;
    let source = match driver.source {
        AnimationRetargetSource::Live(entity) => {
            SourcePose::Live(Rig::resolve(world, entity.resolve(world, owner)?)?)
        }
        AnimationRetargetSource::Clip { clip, time } => SourcePose::Clip(
            world
                .resource::<Assets<SkeletalAnimationClip>>()
                .get(clip)?,
            time,
        ),
    };
    let cached = bindings.get(&owner).is_some_and(|cached| {
        cached.map == *map
            && std::ptr::eq(cached.source.skeleton(), source.skeleton())
            && std::ptr::eq(cached.target.skeleton(), target.skin.skeleton())
    });
    if !cached {
        let binding = map.bind(source.skeleton(), target.skin.skeleton()).ok()?;
        let retained = match &source {
            SourcePose::Live(rig) => RetainedSkeleton::Skin(rig.skin.clone()),
            SourcePose::Clip(clip, _) => RetainedSkeleton::Clip(Arc::clone(&clip.skeleton)),
        };
        bindings.insert(
            owner,
            RuntimeBinding {
                map: map.clone(),
                source: retained,
                target: target.skin.clone(),
                binding,
                job: StagedJob::default(),
            },
        );
    }
    let RuntimeBinding { binding, job, .. } = bindings.get_mut(&owner)?;
    job.reads.clear();
    job.writes.clear();
    for &rule in &binding.rules {
        let animated = source.sample(world, rule.source, &mut job.reads)?;
        let sample = rule.sample(animated).ok()?;
        let entity = target.skin.joints()[rule.target];
        let base = *world.get::<Transform3d>(entity)?;
        let relay = target.relay_frame(world, rule.target, &mut job.reads)?;
        let mut local =
            base.with_rotation((relay.rotation.conjugate() * sample.rotation).normalize());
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
    Some(job)
}

enum SourcePose<'a> {
    Live(Rig<'a>),
    Clip(&'a SkeletalAnimationClip, Duration),
}

impl SourcePose<'_> {
    fn skeleton(&self) -> &SkeletonAsset {
        match self {
            Self::Live(rig) => rig.skin.skeleton(),
            Self::Clip(clip, _) => clip.skeleton(),
        }
    }

    fn sample(&self, world: &World, index: usize, reads: &mut Vec<Entity>) -> Option<Transform3d> {
        match self {
            Self::Live(rig) => {
                let entity = rig.skin.joints()[index];
                reads.push(entity);
                let local = *world.get::<Transform3d>(entity)?;
                if !local.rotation.is_finite() {
                    return None;
                }
                let relay = rig.relay_frame(world, index, reads)?;
                Some(Transform3d {
                    translation: relay.affine.transform_point3(local.translation),
                    rotation: (relay.rotation * local.orientation()).normalize(),
                    ..local
                })
            }
            Self::Clip(clip, time) => clip.sample_joint(index, *time),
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
                frame.affine = local.affine() * frame.affine;
                frame.rotation = (local.orientation() * frame.rotation).normalize();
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
