use super::{
    CameraBrain3d, CameraShot3d, FlyCamera3d, LensTracks, OrbitCamera3d, OrbitCameraState3d,
    SpringArm3d, SpringArmState3d, VirtualCamera3d,
};
use crate::{
    blend::{EntityOrigin, ShotIndex, ShotOrigin},
    effects::CameraCutReader,
};
use nara_app::{FixedTime, VirtualTime};
use nara_core::{Affine3A, ViewportRect};
use nara_ecs::{
    ChildOf, Children, Entity, In, Local, Query, QueryState, Res, Resource, SystemParam,
    SystemResult, Without, World, bevy_ecs::entity::EntityHashMap,
};
use nara_render_3d::Camera3d;
use nara_render_data::Projection3d;
use nara_scene::{
    Name, SceneMember, SpatialRoots, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    spatial::{
        DAffine3, GlobalTransform, InheritedVisibility, SpatialAffineOverride, Transform,
        has_valid_spatial_ancestry,
    },
};

type Candidate<'a> = (
    Entity,
    &'a VirtualCamera3d,
    &'a GlobalTransform,
    &'a InheritedVisibility,
    Option<&'a Name>,
    Option<&'a SceneMember>,
);
type VirtualCameras3d<'w, 's> = Query<'w, 's, Candidate<'static>>;

/// Unshaken world poses of directed cameras and their descendants. View extraction reads
/// these poses before applying per-camera effects. Presentation consumers can fall back to
/// the entity's spatial pose when it has no entry in this snapshot.
#[derive(Default, Resource)]
pub struct CameraPresentationPoses3d {
    directors: EntityHashMap<Affine3A>,
    poses: EntityHashMap<Affine3A>,
}

impl CameraPresentationPoses3d {
    #[must_use]
    pub fn get(&self, entity: Entity) -> Option<Affine3A> {
        self.poses.get(&entity).copied()
    }
}

pub(super) fn rebase_brains(
    mut brains: Query<(Entity, &mut CameraBrain3d)>,
    mut roots: SpatialRoots,
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
) {
    for (camera, mut brain) in &mut brains {
        let state = brain.blend_state_mut();
        state.end_manual_transition();
        state.rebase_shots(
            EntityOrigin::new(camera, &mut roots),
            &poses,
            -event.delta,
            |mut shot, translate| {
                shot.pose.translation = translate(shot.pose.translation.into()).into();
                shot
            },
        );
    }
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
    global: &GlobalTransform,
    projection: Projection3d,
    lenses: &LensTracks,
) -> CameraShot3d {
    let pose = global.affine();
    let shot = CameraShot3d::new(pose, projection);
    lenses
        .sample_presented(entity, global)
        .map_or(shot, |lens| shot.with_lens(lens))
}

type RigShotSource = (
    Option<(&'static SpringArm3d, &'static SpringArmState3d)>,
    Option<(&'static OrbitCamera3d, &'static OrbitCameraState3d)>,
);

#[derive(SystemParam)]
pub(super) struct ShotOrigins3d<'w, 's> {
    rigs: Query<'w, 's, RigShotSource, (Without<ChildOf>, Without<FlyCamera3d>)>,
    roots: SpatialRoots<'w, 's>,
}

impl ShotOrigins3d<'_, '_> {
    fn fallback(&mut self, camera: Entity) -> ShotOrigin {
        let target = self.rigs.get(camera).ok().and_then(|(arm, orbit)| {
            arm.and_then(|(_, state)| state.target())
                .or_else(|| orbit.and_then(|(_, state)| state.target()))
        });
        match target {
            Some(target) if target == camera => ShotOrigin::World {
                exempt: self.roots.is_exempt(camera),
            },
            Some(target) => ShotOrigin::new(target, &mut self.roots),
            None => ShotOrigin::new(camera, &mut self.roots),
        }
    }
}

fn advance_brain(
    brain: &mut CameraBrain3d,
    shots: &VirtualCameras3d<'_, '_>,
    index: &ShotIndex,
    lenses: &LensTracks,
    (camera, fallback): (Entity, CameraShot3d),
    origins: &mut ShotOrigins3d,
    delta: f64,
) -> bool {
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
    let fallback_origin = origins.fallback(camera);
    let origin = entity.map_or_else(
        || fallback_origin.clone(),
        |entity| ShotOrigin::new(entity, &mut origins.roots),
    );
    state.set_shot_origin(origin, fallback_origin);
    state.sample(
        if retargeted { 0.0 } else { delta },
        shot,
        CameraShot3d::mix_in_progress,
    );
    cut.is_some()
}

type BrainCameras<'w, 's> = Query<
    'w,
    's,
    (
        &'static Camera3d,
        &'static GlobalTransform,
        &'static InheritedVisibility,
        &'static mut CameraBrain3d,
        Entity,
    ),
>;

pub(super) fn advance_camera_frame(world: &mut World) -> SystemResult {
    let time = *world.resource::<VirtualTime>();
    sample_camera_frame(world, time.delta.as_secs_f64())
}

pub(super) fn resample_camera_frame(world: &mut World) -> SystemResult {
    sample_camera_frame(world, 0.0)
}

fn sample_camera_frame(world: &mut World, delta: f64) -> SystemResult {
    super::lens::sync_lens_projection(world)?;
    // The cached system gives PostUpdate and paused Extract a single cut cursor per world.
    let frame = world.resource::<VirtualTime>().frame;
    world.run_system_cached_with(advance_brains, (delta, frame))?;
    Ok(())
}

fn advance_brains(
    In((delta, frame)): In<(f64, u64)>,
    mut brains: BrainCameras,
    shots: VirtualCameras3d,
    lenses: LensTracks,
    mut cuts: CameraCutReader,
    mut index: Local<ShotIndex>,
    mut origins: ShotOrigins3d,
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
            let delta = if brain.blend_state_mut().fixed_cut_frame == Some(frame) {
                0.0
            } else {
                delta
            };
            advance_brain(
                &mut brain,
                &shots,
                &index,
                &lenses,
                (entity, fallback),
                &mut origins,
                delta,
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
    (time, frame): (Res<FixedTime>, Res<VirtualTime>),
    mut index: Local<ShotIndex>,
    mut origins: ShotOrigins3d,
) {
    let mut indexed = false;
    for (camera, global, visibility, mut brain, entity) in &mut brains {
        if !camera.enabled || !visibility.get() {
            continue;
        }
        let fallback = lens_shot(entity, global, camera.projection, &lenses);
        if time.is_exact_frame() || brain.blend_state_mut().has_pending_cut() {
            if !indexed {
                index_shots(&shots, &mut index);
                indexed = true;
            }
            if advance_brain(
                &mut brain,
                &shots,
                &index,
                &lenses,
                (entity, fallback),
                &mut origins,
                0.0,
            ) {
                brain.blend_state_mut().fixed_cut_frame = Some(frame.frame);
            }
            continue;
        }
        resample_live_shot(
            &mut brain,
            &shots,
            &lenses,
            (entity, fallback),
            &mut origins,
        );
    }
}

fn live_endpoint(
    brain: &CameraBrain3d,
    shots: &VirtualCameras3d,
    lenses: &LensTracks,
    fallback: CameraShot3d,
) -> Option<CameraShot3d> {
    match brain.active() {
        Some(entity) => {
            let item = shots.get(entity).ok()?;
            (item.1.channel == brain.channel && eligible(item))
                .then(|| sample_shot(item, fallback, lenses))
        }
        None => brain.current_shot().map(|_| fallback),
    }
}

fn resample_live_shot(
    brain: &mut CameraBrain3d,
    shots: &VirtualCameras3d,
    lenses: &LensTracks,
    (entity, fallback): (Entity, CameraShot3d),
    origins: &mut ShotOrigins3d,
) {
    let Some(shot) = live_endpoint(brain, shots, lenses, fallback) else {
        return;
    };
    let fallback_origin = origins.fallback(entity);
    let origin = brain.active().map_or_else(
        || fallback_origin.clone(),
        |source| ShotOrigin::new(source, &mut origins.roots),
    );
    let state = brain.blend_state_mut();
    state.set_shot_origin(origin, fallback_origin);
    state.sample(0.0, shot, CameraShot3d::mix_in_progress);
}

pub(super) fn refresh_active_brains(
    mut brains: BrainCameras,
    shots: VirtualCameras3d,
    lenses: LensTracks,
    mut origins: ShotOrigins3d,
) {
    for (camera, global, visibility, mut brain, entity) in &mut brains {
        if camera.enabled && visibility.get() {
            let fallback = lens_shot(entity, global, camera.projection, &lenses);
            resample_live_shot(
                &mut brain,
                &shots,
                &lenses,
                (entity, fallback),
                &mut origins,
            );
        }
    }
}

pub(super) fn refresh_presented_lenses(
    mut brains: BrainCameras,
    shots: VirtualCameras3d,
    lenses: LensTracks,
) {
    for (camera, global, visibility, mut brain, entity) in &mut brains {
        if camera.enabled
            && visibility.get()
            && let Some(current) = brain.current_shot()
            && let Some(shot) = live_endpoint(
                &brain,
                &shots,
                &lenses,
                lens_shot(entity, global, camera.projection, &lenses),
            )
        {
            let state = brain.blend_state_mut();
            let shot = CameraShot3d {
                pose: current.pose,
                ..shot
            };
            state.sample(0.0, shot, |from, to, weight| CameraShot3d {
                pose: current.pose,
                ..CameraShot3d::mix_in_progress(from, to, weight)
            });
        }
    }
}

type DirectedCameras = QueryState<(
    Entity,
    &'static Camera3d,
    &'static InheritedVisibility,
    &'static CameraBrain3d,
)>;

pub(super) fn publish_brain_poses(
    world: &mut World,
    cameras: &mut DirectedCameras,
    mut pending: Local<Vec<(Entity, DAffine3)>>,
) {
    world.resource_scope(
        |world, mut presentation: nara_ecs::Mut<CameraPresentationPoses3d>| {
            presentation.directors.clear();
            for (entity, camera, visibility, brain) in cameras.iter(world) {
                if camera.enabled
                    && visibility.get()
                    && has_valid_spatial_ancestry(world, entity)
                    && let Some(pose) = directed_pose(brain)
                {
                    presentation.directors.insert(entity, pose);
                }
            }
            publish_directed_descendants(world, &mut presentation, &mut pending);
        },
    );
}

fn directed_pose(brain: &CameraBrain3d) -> Option<Affine3A> {
    if brain.active().is_some() || brain.is_directed_blend() {
        brain
            .current_shot()
            .map(|shot| shot.pose)
            .filter(Affine3A::is_finite)
    } else {
        None
    }
}

fn publish_directed_descendants(
    world: &World,
    presentation: &mut CameraPresentationPoses3d,
    pending: &mut Vec<(Entity, DAffine3)>,
) {
    presentation.poses.clear();
    pending.extend(
        presentation
            .directors
            .keys()
            .map(|&entity| (entity, DAffine3::IDENTITY)),
    );
    while let Some((entity, parent)) = pending.pop() {
        if presentation.poses.contains_key(&entity) {
            continue;
        }
        // A nested director supplies its own world pose. Relays pass the parent's exact pose
        // through, including a disabled relay and an attachment's parent-relative affine.
        let pose = if let Some(shot) = presentation.directors.get(&entity) {
            shot.as_daffine3()
        } else if let Some(exact) = world.get::<SpatialAffineOverride>(entity) {
            parent * exact.0
        } else if let Some(local) = world.get::<Transform>(entity) {
            parent * local.affine().as_daffine3()
        } else {
            parent
        };
        let pose_f32 = pose.as_affine3a();
        if !pose_f32.is_finite() {
            continue;
        }
        presentation.poses.insert(entity, pose_f32);
        if let Some(children) = world.get::<Children>(entity) {
            pending.extend(children.iter().map(|&child| (child, pose)));
        }
    }
}
