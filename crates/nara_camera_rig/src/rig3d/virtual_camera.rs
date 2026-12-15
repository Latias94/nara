use super::{CameraBrain3d, CameraShot3d, LensTracks, VirtualCamera3d};
use crate::effects::CameraCutReader;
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
    Easing, Name, SceneMember, SpatialRoots3d, WorldOriginRebaseEvent,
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

/// Tracks transition time and the rig pose underlying the directed camera.
#[derive(Component, Default)]
#[component(clone_behavior = Ignore)]
pub(super) struct CameraBlendTiming3d {
    blend: Option<BlendTiming>,
    pose: Option<PublishedPose>,
}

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

#[derive(Clone, Copy)]
struct BlendTiming {
    active: Option<Entity>,
    current: CameraShot3d,
    duration: f32,
    elapsed: f64,
    easing: Easing,
}

impl BlendTiming {
    fn matches(self, brain: &CameraBrain3d) -> bool {
        self.active == brain.active()
            && (self.elapsed / f64::from(self.duration)) as f32 == brain.blend_progress()
            && brain.current_shot().is_some_and(|shot| {
                shot.pose == self.current.pose
                    && shot.projection == self.current.projection
                    && shot.lens == self.current.lens
            })
    }
}

pub(super) fn discard_brain_timing(event: On<Discard<CameraBrain3d>>, mut world: DeferredWorld) {
    let pose = world
        .get_mut::<CameraBlendTiming3d>(event.entity)
        .and_then(|mut timing| {
            timing.blend = None;
            timing.pose.take()
        });
    if let Some(pose) = pose
        && let Some(mut local) = world.get_mut::<Transform3d>(event.entity)
    {
        let mut restored = *local;
        pose.restore(&mut restored);
        local.set_if_neq(restored);
    }
}

pub(super) fn restore_brain_poses(
    mut cameras: Query<(&mut Transform3d, &mut CameraBlendTiming3d)>,
) {
    for (mut local, mut timing) in &mut cameras {
        if let Some(pose) = timing.pose.take() {
            let mut restored = *local;
            pose.restore(&mut restored);
            local.set_if_neq(restored);
        }
    }
}

pub(super) fn rebase_brain_poses(
    mut cameras: Query<(Entity, &mut CameraBlendTiming3d)>,
    mut roots: SpatialRoots3d,
    event: Res<WorldOriginRebaseEvent>,
) {
    for (entity, mut timing) in &mut cameras {
        if let Some(pose) = timing.pose.as_mut()
            && roots.contains(entity)
        {
            pose.base.translation -= event.delta;
            pose.shot.translation -= event.delta;
        }
    }
}

pub(super) fn rebase_brain(
    brain: &mut CameraBrain3d,
    timing: &mut CameraBlendTiming3d,
    delta: Vec3,
) {
    let tracked = timing.blend.filter(|blend| blend.matches(brain));
    let current = brain.current_shot();
    if current.is_none() && brain.blend_progress() == 1.0 {
        return;
    }
    let state = brain.blend_state_mut();
    let active = state.active();
    let translate = |mut shot: CameraShot3d| {
        shot.pose.translation = (Vec3::from(shot.pose.translation) - delta).into();
        shot
    };
    let keep = |_, shot, _| shot;
    timing.blend = if let Some(mut blend) = tracked {
        // At zero eased weight, advance returns the frozen start without calling the mixer.
        let mut start = blend.current;
        state.advance(0.0, blend.current, |from, shot, _| {
            start = from;
            shot
        });
        let start = translate(start);
        // Seed the translated origin, then restore the exact elapsed time and displayed lens.
        state.advance(f64::from(blend.duration), start, keep);
        state.retarget(active, start, blend.duration, blend.easing, true);
        blend.current = state.advance(blend.elapsed, translate(blend.current), keep);
        Some(blend)
    } else {
        // The public state has no duration or easing accessors. End an untracked transition
        // at its translated current shot. Retarget preserves both active and pending cuts.
        let current = current.map(translate);
        let fallback = current
            .unwrap_or_else(|| CameraShot3d::new(Affine3A::IDENTITY, Projection3d::default()));
        state.retarget(active, fallback, 0.0, Easing::Linear, true);
        if let Some(current) = current {
            state.advance(0.0, current, keep);
        }
        None
    };
}

fn eligible((_, settings, global, visibility, ..): Candidate<'_>, channel: u32) -> bool {
    if !(settings.enabled && settings.channel == channel && visibility.get()) {
        return false;
    }
    let pose = global.affine();
    let determinant = pose.matrix3.determinant();
    pose.is_finite() && determinant.is_finite() && determinant != 0.0
}

fn priority(&(entity, settings, ..): &Candidate<'_>) -> (std::cmp::Reverse<i32>, u64) {
    (std::cmp::Reverse(settings.priority), entity.to_bits())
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
    timing: &mut CameraBlendTiming3d,
    shots: &VirtualCameras3d<'_, '_>,
    lenses: &LensTracks,
    fallback: CameraShot3d,
    delta: f64,
) {
    let tracked = timing.blend.filter(|blend| blend.matches(brain));
    let channel = brain.channel;
    let default_duration = brain.default_blend_duration;
    let default_easing = brain.default_blend_easing;
    let state = brain.blend_state_mut();
    let live_shot = state.timeline_shot(|entity| {
        let item = shots.get(entity).ok()?;
        eligible(item, channel).then_some(item)
    });
    let (chosen, cut) = live_shot.map_or_else(
        || {
            (
                shots
                    .iter()
                    .filter(|&item| eligible(item, channel))
                    .min_by_key(priority),
                None,
            )
        },
        |(shot, seconds)| (Some(shot), seconds),
    );
    let (entity, shot) = chosen.map_or((None, fallback), |item| {
        (Some(item.0), sample_shot(item, fallback, lenses))
    });
    let (duration, easing) = chosen
        .map(|(_, settings, ..)| settings)
        .filter(|settings| settings.blend_duration.is_finite() && settings.blend_duration > 0.0)
        .map_or((default_duration, default_easing), |settings| {
            (settings.blend_duration, settings.blend_easing)
        });
    let duration = cut.unwrap_or(duration);
    let retargeted = state.retarget(entity, fallback, duration, easing, cut.is_some());
    let current = state.advance(
        if retargeted { 0.0 } else { delta },
        shot,
        CameraShot3d::mix_in_progress,
    );
    timing.blend = if retargeted {
        (state.progress() == 0.0).then_some(BlendTiming {
            active: entity,
            current,
            duration,
            elapsed: 0.0,
            easing,
        })
    } else {
        tracked.and_then(|mut blend| {
            blend.elapsed += delta;
            blend.current = current;
            (blend.elapsed < f64::from(blend.duration)).then_some(blend)
        })
    };
}

type BrainCameras<'w, 's> = Query<
    'w,
    's,
    (
        &'static Camera3d,
        &'static GlobalTransform3d,
        &'static InheritedVisibility,
        &'static mut CameraBrain3d,
        &'static mut CameraBlendTiming3d,
        Entity,
    ),
>;

pub(super) fn advance_camera_frame(world: &mut World) -> SystemResult {
    super::sync_lens_projection(world)?;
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
) {
    queue_timeline_cuts::<false>(&mut brains, &shots, &mut cuts);
    for (camera, global, visibility, mut brain, mut timing, entity) in &mut brains {
        if camera.enabled && visibility.get() {
            let fallback = lens_shot(entity, global, camera.projection, &lenses);
            advance_brain(
                &mut brain,
                &mut timing,
                &shots,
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
) {
    queue_timeline_cuts::<true>(&mut brains, &shots, &mut cuts);
}

fn queue_timeline_cuts<const FIXED: bool>(
    brains: &mut BrainCameras,
    shots: &VirtualCameras3d,
    cuts: &mut CameraCutReader,
) {
    cuts.for_each::<FIXED>(|cut| {
        for (_, _, _, mut brain, ..) in &mut *brains {
            if let Some((entity, ..)) = shots
                .iter()
                .filter(|&item @ (entity, _, _, _, name, member)| {
                    eligible(item, brain.channel) && cut.matches(entity, name, member)
                })
                .min_by_key(|(entity, ..)| entity.to_bits())
            {
                brain.blend_state_mut().queue_cut(entity, cut.duration());
            }
        }
    });
}

pub(super) fn resample_active_brains(
    mut brains: BrainCameras,
    shots: VirtualCameras3d,
    lenses: LensTracks,
) {
    for (camera, global, visibility, mut brain, mut timing, entity) in &mut brains {
        if !camera.enabled || !visibility.get() {
            continue;
        }
        let fallback = lens_shot(entity, global, camera.projection, &lenses);
        let shot = match brain.active() {
            Some(entity) => {
                let Ok(item) = shots.get(entity) else {
                    continue;
                };
                if !eligible(item, brain.channel) {
                    continue;
                }
                sample_shot(item, fallback, &lenses)
            }
            None if timing.blend.is_some() => fallback,
            None => continue,
        };
        let tracked = timing.blend.as_mut().filter(|blend| blend.matches(&brain));
        let current = brain
            .blend_state_mut()
            .advance(0.0, shot, CameraShot3d::mix_in_progress);
        if let Some(blend) = tracked {
            blend.current = current;
        }
    }
}

type DirectedCameras = QueryState<
    (
        Entity,
        &'static Camera3d,
        &'static InheritedVisibility,
        &'static CameraBrain3d,
        &'static CameraBlendTiming3d,
    ),
    With<Transform3d>,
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
    for (entity, camera, visibility, brain, timing) in cameras.iter(world) {
        if camera.enabled
            && visibility.get()
            && (brain.active().is_some() || timing.blend.is_some())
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
                world.get_mut::<CameraBlendTiming3d>(node).unwrap().pose =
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
