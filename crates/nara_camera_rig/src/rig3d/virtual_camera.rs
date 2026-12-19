use super::{CameraBrain3d, CameraShot3d, LensTracks, VirtualCamera3d};
use crate::{blend::ShotIndex, effects::CameraCutReader};
use nara_app::VirtualTime;
use nara_core::{Affine3A, Vec3, ViewportRect};
use nara_ecs::{
    Component, DetectChangesMut, Entity, Local, On, Query, QueryState, Res, SystemResult, With,
    World,
    bevy_ecs::{entity::EntityHashMap, lifecycle::Discard, world::DeferredWorld},
};
use nara_render_3d::Camera3d;
use nara_render_data::Projection3d;
use nara_scene::{
    Name, SceneMember, SpatialRoots3d, WorldOriginRebaseEvent,
    spatial::{GlobalTransform3d, InheritedVisibility, Transform3d},
};

use nara_scene::spatial::hierarchy_into;

type Candidate<'a> = (
    Entity,
    &'a VirtualCamera3d,
    &'a GlobalTransform3d,
    &'a InheritedVisibility,
    Option<&'a Name>,
    Option<&'a SceneMember>,
);
type VirtualCameras3d<'w, 's> = Query<'w, 's, Candidate<'static>>;

/// The rig pose underlying a published directed camera pose.
#[derive(Component, Default)]
#[component(clone_behavior = Ignore)]
pub(super) struct CameraBrainPose3d(Option<PublishedPose>);

struct PublishedPose {
    base: Transform3d,
    shot: Transform3d,
}

impl PublishedPose {
    fn restore(self, local: &mut Transform3d) {
        // Keep authored edits made while the brain controlled the camera.
        if local.rotation == self.shot.rotation {
            local.rotation = self.base.rotation;
        }
        for axis in 0..3 {
            if local.translation[axis] == self.shot.translation[axis] {
                local.translation[axis] = self.base.translation[axis];
            }
            if local.scale[axis] == self.shot.scale[axis] {
                local.scale[axis] = self.base.scale[axis];
            }
        }
    }
}

pub(super) fn discard_brain_pose(event: On<Discard<CameraBrain3d>>, mut world: DeferredWorld) {
    let pose = world
        .get_mut::<CameraBrainPose3d>(event.entity)
        .and_then(|mut published| published.0.take());
    if let Some(pose) = pose
        && let Some(mut local) = world.get_mut::<Transform3d>(event.entity)
    {
        let mut restored = *local;
        pose.restore(&mut restored);
        local.set_if_neq(restored);
    }
}

pub(super) fn restore_brain_poses(mut cameras: Query<(&mut Transform3d, &mut CameraBrainPose3d)>) {
    for (mut local, mut published) in &mut cameras {
        if let Some(pose) = published.0.take() {
            let mut restored = *local;
            pose.restore(&mut restored);
            local.set_if_neq(restored);
        }
    }
}

pub(super) fn rebase_brain_poses(
    mut cameras: Query<(Entity, &mut CameraBrainPose3d)>,
    mut roots: SpatialRoots3d,
    event: Res<WorldOriginRebaseEvent>,
) {
    for (entity, mut published) in &mut cameras {
        if let Some(pose) = published.0.as_mut()
            && roots.contains(entity)
        {
            pose.base.translation -= event.delta;
            pose.shot.translation -= event.delta;
        }
    }
}

pub(super) fn rebase_brain(brain: &mut CameraBrain3d, delta: Vec3) {
    let state = brain.blend_state_mut();
    state.end_manual_transition();
    state.rebase(|mut shot| {
        shot.pose.translation = (Vec3::from(shot.pose.translation) - delta).into();
        shot
    });
}

fn eligible((_, settings, global, visibility, ..): Candidate<'_>) -> bool {
    if !(settings.enabled && visibility.get()) {
        return false;
    }
    let pose = global.affine();
    let determinant = pose.matrix3.determinant();
    pose.is_finite() && determinant.is_finite() && determinant != 0.0
}

fn index_shots(shots: &VirtualCameras3d<'_, '_>, index: &mut ShotIndex) {
    index.rebuild(
        shots
            .iter()
            .filter(|&item| eligible(item))
            .map(|(entity, settings, ..)| (settings.channel, settings.priority, entity)),
    );
}

fn sample_shot(
    (entity, settings, global, ..): Candidate<'_>,
    fallback: CameraShot3d,
    lenses: &LensTracks,
) -> CameraShot3d {
    let unit_viewport = ViewportRect {
        physical_x: 0,
        physical_y: 0,
        physical_width: 1,
        physical_height: 1,
    };
    let projection = settings
        .projection
        .filter(|projection| {
            projection
                .view_mapping(global.matrix(), unit_viewport)
                .is_some()
        })
        .unwrap_or(fallback.projection);
    lens_shot(entity, global, projection, lenses)
}

fn lens_shot(
    entity: Entity,
    global: &GlobalTransform3d,
    projection: Projection3d,
    lenses: &LensTracks,
) -> CameraShot3d {
    let pose = global.affine();
    let shot = CameraShot3d::new(pose, projection);
    lenses
        .sample(entity, pose)
        .map_or(shot, |lens| shot.with_lens(lens))
}

fn advance_brain(
    brain: &mut CameraBrain3d,
    shots: &VirtualCameras3d<'_, '_>,
    index: &ShotIndex,
    lenses: &LensTracks,
    fallback: CameraShot3d,
    delta: f64,
) {
    let channel = brain.channel;
    let default = (brain.default_blend_duration, brain.default_blend_easing);
    let state = brain.blend_state_mut();
    let live_shot = state.timeline_shot(|entity| {
        let item = shots.get(entity).ok()?;
        (item.1.channel == channel && eligible(item)).then_some(item)
    });
    let (chosen, cut) = live_shot.map_or_else(
        || {
            (
                index
                    .channel(channel)
                    .next()
                    .and_then(|entity| shots.get(entity).ok()),
                None,
            )
        },
        |(shot, seconds)| (Some(shot), seconds),
    );
    let (entity, shot) = chosen.map_or((None, fallback), |item| {
        (Some(item.0), sample_shot(item, fallback, lenses))
    });
    let (duration, easing) = chosen.map_or(default, |(_, settings, ..)| {
        settings
            .transition
            .resolve((settings.blend_duration, settings.blend_easing), default)
    });
    let duration = cut.unwrap_or(duration);
    let retargeted = state.retarget(entity, fallback, duration, easing, cut.is_some());
    if retargeted {
        state.mark_directed();
    }
    state.sample(
        if retargeted { 0.0 } else { delta },
        shot,
        CameraShot3d::mix_in_progress,
    );
}

type BrainCameras<'w, 's> = Query<
    'w,
    's,
    (
        &'static Camera3d,
        &'static GlobalTransform3d,
        &'static InheritedVisibility,
        &'static mut CameraBrain3d,
        Entity,
    ),
>;

pub(super) fn advance_camera_frame(world: &mut World) -> SystemResult {
    super::lens::sync_lens_projection(world)?;
    // The cached system gives PostUpdate and paused Extract a single cut cursor per world.
    world.run_system_cached(advance_brains)?;
    Ok(())
}

fn advance_brains(
    mut brains: BrainCameras,
    shots: VirtualCameras3d,
    lenses: LensTracks,
    mut cuts: CameraCutReader,
    time: Res<VirtualTime>,
    mut index: Local<ShotIndex>,
) {
    if brains.is_empty() {
        // Consume timeline edges even when no brain is present to receive them.
        cuts.discard::<false>();
        return;
    }
    index_shots(&shots, &mut index);
    cuts.for_each::<false>(|cut| route_cut(&mut brains, &shots, &index, cut));
    for (camera, global, visibility, mut brain, entity) in &mut brains {
        if camera.enabled && visibility.get() {
            let fallback = lens_shot(entity, global, camera.projection, &lenses);
            advance_brain(
                &mut brain,
                &shots,
                &index,
                &lenses,
                fallback,
                time.delta.as_secs_f64(),
            );
        }
    }
}

pub(super) fn queue_fixed_timeline_cuts(
    mut brains: BrainCameras,
    shots: VirtualCameras3d,
    mut cuts: CameraCutReader,
    mut index: Local<ShotIndex>,
) {
    if brains.is_empty() {
        cuts.discard::<true>();
        return;
    }
    let mut indexed = false;
    cuts.for_each::<true>(|cut| {
        if !indexed {
            index_shots(&shots, &mut index);
            indexed = true;
        }
        route_cut(&mut brains, &shots, &index, cut);
    });
}

fn route_cut(
    brains: &mut BrainCameras,
    shots: &VirtualCameras3d,
    index: &ShotIndex,
    cut: crate::effects::CameraCut<'_>,
) {
    for (_, _, _, mut brain, _) in &mut *brains {
        if let Some((entity, ..)) = index
            .channel(brain.channel)
            .filter_map(|entity| shots.get(entity).ok())
            .filter(|&(entity, _, _, _, name, member)| cut.matches(entity, name, member))
            .min_by_key(|(entity, ..)| entity.to_bits())
        {
            brain.blend_state_mut().queue_cut(entity, cut.duration());
        }
    }
}

pub(super) fn resample_active_brains(
    mut brains: BrainCameras,
    shots: VirtualCameras3d,
    lenses: LensTracks,
) {
    for (camera, global, visibility, mut brain, entity) in &mut brains {
        if !camera.enabled || !visibility.get() {
            continue;
        }
        let fallback = lens_shot(entity, global, camera.projection, &lenses);
        let shot = match brain.active() {
            Some(entity) => {
                let Ok(item) = shots.get(entity) else {
                    continue;
                };
                if item.1.channel != brain.channel || !eligible(item) {
                    continue;
                }
                sample_shot(item, fallback, &lenses)
            }
            None if brain.is_directed_blend() => fallback,
            None => continue,
        };
        brain
            .blend_state_mut()
            .sample(0.0, shot, CameraShot3d::mix_in_progress);
    }
}

type DirectedCameras = QueryState<
    (
        Entity,
        &'static Camera3d,
        &'static InheritedVisibility,
        &'static CameraBrain3d,
    ),
    (With<Transform3d>, With<CameraBrainPose3d>),
>;

#[derive(Default)]
pub(super) struct DirectedPoseWork {
    shots: EntityHashMap<CameraShot3d>,
    resolved: EntityHashMap<(Affine3A, bool)>,
    path: Vec<Entity>,
}

pub(super) fn publish_brain_poses(
    world: &mut World,
    cameras: &mut DirectedCameras,
    mut work: Local<DirectedPoseWork>,
) {
    let DirectedPoseWork {
        shots,
        resolved,
        path,
    } = &mut *work;
    shots.clear();
    resolved.clear();
    for (entity, camera, visibility, brain) in cameras.iter(world) {
        if camera.enabled
            && visibility.get()
            && (brain.active().is_some() || brain.is_directed_blend())
            && let Some(shot) = brain.current_shot()
        {
            shots.insert(entity, shot);
        }
    }
    for &entity in shots.keys() {
        if resolved.contains_key(&entity) || !hierarchy_into(world, entity, path) {
            continue;
        }
        let mut parent_pose = Affine3A::IDENTITY;
        let mut changed = false;
        // Resolve each ancestor before converting its children's world shots to local poses.
        // The hierarchy walk includes disabled and transformless parents, as propagation does.
        for &node in path.iter().rev() {
            if let Some(&(pose, branch_changed)) = resolved.get(&node) {
                (parent_pose, changed) = (pose, branch_changed);
                continue;
            }
            let mut local = world.get::<Transform3d>(node).copied();
            if let Some(shot) = shots.get(&node)
                && let Some(base) = local
                && let Some(pose) = directed_local(parent_pose, shot.pose)
            {
                world.get_mut::<CameraBrainPose3d>(node).unwrap().0 =
                    Some(PublishedPose { base, shot: pose });
                changed |= world.get_mut::<Transform3d>(node).unwrap().set_if_neq(pose);
                local = Some(pose);
            }
            parent_pose = if changed {
                local.map_or(parent_pose, |pose| parent_pose * pose.affine())
            } else {
                world
                    .get::<GlobalTransform3d>(node)
                    .map_or(parent_pose, GlobalTransform3d::affine)
            };
            resolved.insert(node, (parent_pose, changed));
        }
    }
}

fn directed_local(parent: Affine3A, shot: Affine3A) -> Option<Transform3d> {
    let affine = parent.inverse() * shot;
    if !affine.is_finite() {
        return None;
    }
    // ECS TRS retains the eye position and a rigid orientation when the local affine shears.
    Transform3d::try_from_affine(affine).or_else(|| {
        Transform3d::IDENTITY
            .try_looking_at(
                -Vec3::from(affine.matrix3.z_axis),
                affine.matrix3.y_axis.into(),
            )
            .map(|pose| pose.with_translation(affine.translation.into()))
    })
}
