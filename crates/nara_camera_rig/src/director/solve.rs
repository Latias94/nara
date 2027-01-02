use super::{ShotKind, ShotPose};
use crate::{
    CameraBrain, CameraPresentationPoses, CameraShot, FlyCamera3d, LensTracks, OrbitCamera3d,
    OrbitCameraState3d, SpringArm3d, SpringArmState3d, VirtualCamera,
};
use crate::{
    blend::{EntityOrigin, ShotIndex, ShotOrigin},
    effects::CameraCutReader,
};
use nara_app::{FixedTime, VirtualTime};
use nara_core::{Affine3A, ViewportRect};
use nara_ecs::{
    ChildOf, Children, Entity, In, Local, Query, QueryState, Res, SystemParam, SystemResult, With,
    Without, World,
};
use nara_render_data::CameraProjection;
use nara_render_data::{Camera, CameraBinding};
use nara_scene::{
    Name, SceneMember, SpatialRoots, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    spatial::{
        AudioListener3d, AudioListenerPoses3d, DAffine3, GlobalTransform, InheritedVisibility,
        SpatialAffineOverride, Transform, has_valid_spatial_ancestry,
    },
};

type Candidate<'a> = (
    Entity,
    &'a VirtualCamera,
    &'a GlobalTransform,
    &'a InheritedVisibility,
    Option<&'a Name>,
    Option<&'a SceneMember>,
);
pub(crate) type Candidates<'w, 's> = Query<'w, 's, Candidate<'static>>;

pub(crate) fn rebase_brains(
    mut brains: Query<(Entity, &mut CameraBrain), nara_ecs::Allow<nara_ecs::Disabled>>,
    mut roots: SpatialRoots,
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
) {
    for (camera, mut brain) in &mut brains {
        let endpoint = brain.state.endpoint.map(|pose| pose.translation.into());
        let state = brain.blend_state_mut();
        state.end_manual_transition();
        let shifted = state.rebase_shots(
            EntityOrigin::new(camera, &mut roots),
            &poses,
            -event.delta,
            endpoint,
            |mut shot, translate| {
                match &mut shot.pose {
                    ShotPose::Pbr(p) => p.translation = translate(p.translation.into()).into(),
                    ShotPose::Flat(p) => {
                        p.translation = translate(p.translation.extend(0.)).truncate()
                    }
                }
                shot
            },
        );
        if let Some((pose, position)) = brain.state.endpoint.as_mut().zip(shifted) {
            pose.translation = position.into();
        }
    }
}

fn eligible((_, settings, global, visibility, ..): Candidate<'_>) -> bool {
    if !(settings.enabled && settings.fields_match() && visibility.get()) {
        return false;
    }
    if settings.kind == ShotKind::Flat2d {
        return crate::projected_pose(global).is_some();
    }
    let pose = global.affine();
    let determinant = pose.matrix3.determinant();
    pose.is_finite() && determinant.is_finite() && determinant != 0.0
}

pub(crate) fn index_shots(shots: &Candidates<'_, '_>, index: &mut ShotIndex) {
    index.rebuild(
        shots
            .iter()
            .filter(|&item| eligible(item))
            .map(|(entity, settings, ..)| {
                ((settings.kind, settings.channel), settings.priority, entity)
            }),
    );
}

fn sample_shot(
    (entity, settings, global, ..): Candidate<'_>,
    fallback: CameraShot,
    lenses: &LensTracks,
) -> CameraShot {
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
    projection: CameraProjection,
    lenses: &LensTracks,
) -> CameraShot {
    let pose = global.affine();
    let shot = CameraShot::new(pose, projection);
    lenses
        .authored(entity)
        .map_or(shot, |lens| shot.with_lens(lens))
}

type RigShotSource = (
    Option<(&'static SpringArm3d, &'static SpringArmState3d)>,
    Option<(&'static OrbitCamera3d, &'static OrbitCameraState3d)>,
);

#[derive(SystemParam)]
pub(crate) struct ShotOrigins3d<'w, 's> {
    eyes: crate::controls::EyeSolver<'w, 's>,
    teles: Query<
        'w,
        's,
        &'static crate::controls::TelephotoState,
        nara_ecs::With<crate::TelephotoRig>,
    >,
    rigs: Query<'w, 's, RigShotSource, (Without<ChildOf>, Without<FlyCamera3d>)>,
    roots: SpatialRoots<'w, 's>,
}

impl ShotOrigins3d<'_, '_> {
    fn fallback(&mut self, camera: Entity) -> ShotOrigin {
        let target = self
            .rigs
            .get(camera)
            .ok()
            .and_then(|(arm, orbit)| {
                arm.and_then(|(_, state)| Some((state.target()?, state.target_exempt)))
                    .or_else(|| {
                        orbit.and_then(|(_, state)| Some((state.target()?, state.target_exempt)))
                    })
            })
            .or_else(|| {
                let tele = self.teles.get(camera).ok()?;
                Some((tele.target?, tele.exempt))
            });
        match target {
            Some((target, _)) if target == camera => ShotOrigin::World {
                exempt: self.roots.is_exempt(camera),
            },
            Some((target, exempt)) => ShotOrigin::Entity(EntityOrigin::with_domain(target, exempt)),
            None => ShotOrigin::new(camera, &mut self.roots),
        }
    }
}

impl CameraBrain {
    pub(crate) fn matches_camera(
        saved: &super::CameraBrainCheckpoint,
        camera: &Camera,
        incarnation: u64,
    ) -> bool {
        saved.incarnation == Some(incarnation) && saved.kind == Some(Self::camera_kind(camera))
    }
    fn camera_kind(camera: &Camera) -> ShotKind {
        if camera.flat().is_some() {
            ShotKind::Flat2d
        } else {
            ShotKind::Pbr3d
        }
    }
    pub(crate) fn bind_camera(&mut self, camera: &Camera, incarnation: u64) {
        if self.state.incarnation.is_some_and(|old| old != incarnation) {
            self.unbind_camera();
        }
        self.select_kind(Self::camera_kind(camera));
        self.state.incarnation = Some(incarnation);
    }
    pub(crate) fn unbind_camera(&mut self) {
        self.state = Default::default();
        self.presented = Default::default();
    }
    fn select_kind(&mut self, kind: ShotKind) {
        if self.state.kind.is_some_and(|k| k != kind) {
            self.unbind_camera();
        }
        self.state.kind = Some(kind);
    }
    pub(crate) fn delta(&mut self, frame: u64, delta: f64) -> f64 {
        if self.presented.prepared.replace(frame) == Some(frame) {
            0.
        } else {
            delta
        }
    }
    // Replaying across or inside a fixed blend rewinds the checkpointed
    // transition elapsed time. Resume the same displayed transition
    // monotonically without leaking host time into fixed sampling. A changed
    // tick, source, occurrence, destination or curve starts fresh.
    pub(crate) fn presentation_delta(&mut self, delta: f64, starting: bool) -> f64 {
        let delta = crate::elapsed_step(delta);
        let Some(id) = self.state.fixed_blend else {
            self.presented.blend = None;
            return if starting { 0. } else { delta };
        };
        if self.state.fixed_blend_generation != self.state.blend.transition_generation() {
            self.state.fixed_blend = None;
            self.presented.blend = None;
            return if starting { 0. } else { delta };
        }
        let Some(blend) = self.transition() else {
            return delta;
        };
        let target = match self.presented.blend {
            Some((last, elapsed)) if last == id && elapsed >= blend.elapsed => {
                (elapsed + delta).min(blend.duration)
            }
            _ if starting => 0.,
            _ => (blend.elapsed + delta).min(blend.duration),
        };
        let advance = if target >= blend.duration {
            blend.duration
        } else {
            (target - blend.elapsed).max(0.)
        };
        self.presented.blend = Some((id, target));
        advance
    }

    pub(crate) fn select_shot(
        &mut self,
        shots: &Candidates,
        index: &ShotIndex,
        (fallback, fallback_origin): (CameraShot, ShotOrigin),
        roots: &mut SpatialRoots,
        mut sample: impl FnMut(Candidate, CameraShot) -> Option<CameraShot>,
    ) -> (CameraShot, bool, bool) {
        let kind = match fallback.pose {
            ShotPose::Flat(_) => ShotKind::Flat2d,
            ShotPose::Pbr(_) => ShotKind::Pbr3d,
        };
        self.select_kind(kind);
        let channel = (kind, self.channel);
        let mut candidate = |entity| {
            let item = shots.get(entity).ok()?;
            ((item.1.kind, item.1.channel) == channel && eligible(item)).then_some(())?;
            Some((item, sample(item, fallback)?))
        };
        let default = (self.default_blend_duration, self.default_blend_easing);
        let state = &mut self.state.blend;
        let mut fixed_tick = None;
        let mut occurrence = None;
        for cut in self.state.pending.drain(..).rev() {
            if let Some(((entity, ..), _)) = index
                .channel(channel)
                .filter(|&e| {
                    shots
                        .get(e)
                        .is_ok_and(|item| cut.matches(e, item.4, item.5))
                })
                .filter_map(&mut candidate)
                .min_by_key(|(item, _)| item.0.to_bits())
            {
                fixed_tick = cut.tick;
                occurrence = cut.occurrence;
                state.queue_cut(entity, cut.duration());
                break;
            }
        }
        let (chosen, cut) = state.timeline_shot(&mut candidate).map_or_else(
            || (index.channel(channel).find_map(candidate), None),
            |(shot, seconds)| (Some(shot), seconds),
        );
        let (entity, shot) = chosen.map_or((None, fallback), |(item, shot)| (Some(item.0), shot));
        let (duration, easing) = chosen.map_or(default, |((_, settings, ..), _)| {
            settings
                .transition
                .resolve((settings.blend_duration, settings.blend_easing), default)
        });
        let source = state.active();
        let retargeted = state.retarget(
            entity,
            fallback,
            cut.unwrap_or(duration),
            easing,
            cut.is_some(),
        );
        if retargeted {
            state.mark_directed();
            self.state.fixed_blend = match (fixed_tick, entity, cut, state.transition()) {
                (Some(tick), Some(target), Some(duration), Some(_)) => Some(super::FixedBlend {
                    source,
                    occurrence,
                    tick,
                    target,
                    duration,
                    easing,
                }),
                _ => None,
            };
            self.state.fixed_blend_generation = state.transition_generation();
            if kind == ShotKind::Pbr3d && state.transition().is_none() {
                self.state.hard_cut = Some(super::HardCut {
                    tick: fixed_tick,
                    sequence: self
                        .state
                        .hard_cut
                        .map_or(1, |cut| cut.sequence.wrapping_add(1)),
                    target: entity,
                });
            }
        }
        let origin = entity.map_or_else(|| fallback_origin.clone(), |e| ShotOrigin::new(e, roots));
        state.set_shot_origin(origin, fallback_origin);
        (shot, retargeted, cut.is_some())
    }
}

/// Only the chosen endpoint participates in the sweep. During a blend, also check
/// the interpolated ray. Only that final ray owns extension history.
fn adopt_shot(
    brain: &mut CameraBrain,
    camera: Entity,
    shot: CameraShot,
    eyes: &mut crate::controls::EyeSolver,
    blend_delta: f64,
    arm_delta: f32,
) {
    let Some(pose) = shot.pose.pbr() else {
        return;
    };
    let previous = brain.state.arm;
    // During a blend only the final ray consumes damping. The destination is a
    // geometric limit, independent of how far the displayed arm has recovered.
    let blending = brain
        .transition()
        .is_some_and(|b| b.elapsed + blend_delta < b.duration);
    let endpoint = eyes.solve(
        camera,
        pose.translation.into(),
        if blending { None } else { previous },
        arm_delta,
    );
    let shot = endpoint.apply(shot);
    brain.state.endpoint = shot.pose.pbr();
    let current = brain
        .state
        .blend
        .sample(blend_delta, shot, CameraShot::mix_in_progress);
    let result = if brain.transition().is_some() {
        let Some(pose) = current.pose.pbr() else {
            return;
        };
        eyes.solve(camera, pose.translation.into(), previous, arm_delta)
    } else {
        endpoint
    };
    brain.state.arm = if brain.active().is_some() || brain.is_directed_blend() {
        result.arm
    } else {
        None
    };
    eyes.commit(camera, result);
    brain.state.blend.constrain(|s| result.apply(s));
}

fn advance_brain<const DISPLAY: bool>(
    brain: &mut CameraBrain,
    shots: &Candidates<'_, '_>,
    index: &ShotIndex,
    lenses: &LensTracks,
    (camera, fallback): (Entity, CameraShot),
    origins: &mut ShotOrigins3d,
    (delta, arm_delta, just_cut): (f64, f32, bool),
) -> bool {
    let origin = origins.fallback(camera);
    let (shot, retargeted, cut) = brain.select_shot(
        shots,
        index,
        (fallback, origin),
        &mut origins.roots,
        |item, base| {
            let shot = sample_shot(item, base, lenses);
            let pose = shot.pose.pbr()?;
            shot.projection
                .view_mapping(pose.into(), ViewportRect::new(0, 0, 1, 1)?)?;
            Some(shot)
        },
    );
    let delta = if DISPLAY {
        brain.presentation_delta(delta, retargeted || just_cut)
    } else {
        delta
    };
    adopt_shot(brain, camera, shot, &mut origins.eyes, delta, arm_delta);
    cut
}

type BrainCameras<'w, 's> = Query<
    'w,
    's,
    (
        &'static Camera,
        Option<&'static CameraBinding>,
        &'static GlobalTransform,
        &'static InheritedVisibility,
        &'static mut CameraBrain,
        Entity,
    ),
>;

// Only extraction owns renderer history. A fixed batch can select several shots or
// be discarded altogether before the next display. Replay of the same branch has
// the same sequence and target, while a replacement at that sequence is a new cut.
pub(crate) fn commit_camera_history(
    mut cameras: Query<(
        &mut Camera,
        &mut CameraBrain,
        Option<&CameraBinding>,
        &InheritedVisibility,
    )>,
) {
    for (mut camera, mut brain, binding, visibility) in &mut cameras {
        if camera.pbr().is_some()
            && camera.is_active(binding, Some(visibility), false)
            && brain.presented.cut != brain.state.hard_cut
        {
            camera.reset_history();
            brain.presented.cut = brain.state.hard_cut;
        }
    }
}

pub(crate) fn advance_camera_frame(world: &mut World) -> SystemResult {
    let time = *world.resource::<VirtualTime>();
    sample_camera_frame(world, time.delta.as_secs_f64())
}

pub(crate) fn resample_camera_frame(world: &mut World) -> SystemResult {
    sample_camera_frame(world, 0.0)
}

fn sample_camera_frame(world: &mut World, delta: f64) -> SystemResult {
    crate::optics::sync_lens_projection(world)?;
    // The cached system gives PostUpdate and paused Extract a single cut cursor per world.
    let frame = world.resource::<VirtualTime>().frame;
    world.run_system_cached_with(advance_brains, (delta, frame))?;
    Ok(())
}

fn advance_brains(
    In((delta, frame)): In<(f64, u64)>,
    mut brains: BrainCameras,
    shots: Candidates,
    lenses: LensTracks,
    mut cuts: CameraCutReader,
    (mut index, now): (Local<ShotIndex>, Res<nara_app::RealTime>),
    mut origins: ShotOrigins3d,
) {
    if brains.is_empty() {
        // Consume timeline edges even when no brain is present to receive them.
        cuts.discard::<false>();
        origins.eyes.prune_confiners();
        return;
    }
    origins.eyes.prune_confiners();
    index_shots(&shots, &mut index);
    cuts.for_each::<false>(|cut| route_cut(&mut brains, cut));
    for (camera, binding, global, visibility, mut brain, entity) in &mut brains {
        if camera.pbr().is_some() && camera.is_active(binding, Some(visibility), false) {
            let fallback = lens_shot(entity, global, camera.projection, &lenses);
            let delta = brain.delta(now.frame, delta);
            let arm_delta = delta as f32;
            let just_cut = brain.blend_state_mut().fixed_cut_frame == Some(frame);
            advance_brain::<true>(
                &mut brain,
                &shots,
                &index,
                &lenses,
                (entity, fallback),
                &mut origins,
                (delta, arm_delta, just_cut),
            );
        }
    }
}

pub(crate) fn queue_fixed_timeline_cuts(mut brains: BrainCameras, mut cuts: CameraCutReader) {
    cuts.for_each::<true>(|cut| route_cut(&mut brains, cut));
}
fn route_cut(brains: &mut BrainCameras, cut: crate::effects::CameraCut) {
    let cut = cut.into_owned();
    for (camera, binding, _, visibility, mut brain, _) in &mut *brains {
        if !camera.is_active(binding, Some(visibility), false) {
            continue;
        }
        brain.select_kind(CameraBrain::camera_kind(camera));
        let pending = &mut brain.state.pending;
        pending.retain(|previous| !previous.same_target(&cut));
        pending.push(cut.clone());
    }
}

// Strict timelines publish only after the fixed schedule succeeds. Solve their
// PBR cuts before returning to the host, leaving Flat cuts for viewport extraction.
pub(crate) fn commit_strict_cuts(world: &mut World) {
    use nara_animation::timeline::{TimelineOutput, TimelineOutputs};
    use nara_app::{RuntimeFault, RuntimeFaultKind, RuntimeFaultReporter};

    fn route(
        mut brains: BrainCameras,
        outputs: Res<TimelineOutputs>,
        members: Query<&SceneMember>,
    ) {
        for (occurrence, event) in outputs.events() {
            if let TimelineOutput::CameraCut(event) = event
                && let Some(mut cut) = crate::effects::CameraCut::from_event(
                    event,
                    members.get(event.entity).ok().copied(),
                    Some(outputs.tick()),
                )
            {
                cut.occurrence = Some(*occurrence);
                route_cut(&mut brains, cut);
            }
        }
    }

    fn solve(world: &mut World) -> SystemResult {
        world.run_system_cached(route)?;
        world.run_system_cached(resample_active_brains::<true>)?;
        world.run_system_cached::<(), _, _>(publish_brain_poses)?;
        world.run_system_cached(refresh_presented_lenses)?;
        Ok(())
    }

    if world
        .resource::<TimelineOutputs>()
        .events()
        .iter()
        .any(|(_, event)| matches!(event, TimelineOutput::CameraCut(_)))
        && solve(world).is_err()
    {
        world
            .resource::<RuntimeFaultReporter>()
            .report(RuntimeFault::engine(
                RuntimeFaultKind::System,
                "camera-rig.strict-cut",
            ));
    }
}

pub(crate) fn resample_active_brains<const AFTER_COMMIT: bool>(
    mut brains: BrainCameras,
    shots: Candidates,
    lenses: LensTracks,
    (time, frame): (Res<FixedTime>, Res<VirtualTime>),
    mut index: Local<ShotIndex>,
    mut origins: ShotOrigins3d,
) {
    origins.eyes.prune_confiners();
    let mut indexed = false;
    for (camera, binding, global, visibility, mut brain, entity) in &mut brains {
        if camera.pbr().is_none() || !camera.is_active(binding, Some(visibility), false) {
            continue;
        }
        // The fixed solve already consumed this tick's arm damping.
        if AFTER_COMMIT && brain.state.pending.is_empty() {
            continue;
        }
        let fallback = lens_shot(entity, global, camera.projection, &lenses);
        if time.is_exact_frame()
            || !brain.state.pending.is_empty()
            || brain.blend_state_mut().has_pending_cut()
        {
            if !indexed {
                index_shots(&shots, &mut index);
                indexed = true;
            }
            if advance_brain::<false>(
                &mut brain,
                &shots,
                &index,
                &lenses,
                (entity, fallback),
                &mut origins,
                (
                    0.,
                    if !AFTER_COMMIT && time.is_exact_frame() {
                        time.delta().as_secs_f32()
                    } else {
                        0.
                    },
                    false,
                ),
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
    brain: &CameraBrain,
    shots: &Candidates,
    lenses: &LensTracks,
    fallback: CameraShot,
) -> Option<CameraShot> {
    match brain.active() {
        Some(entity) => {
            let item = shots.get(entity).ok()?;
            (item.1.kind == ShotKind::Pbr3d && item.1.channel == brain.channel && eligible(item))
                .then(|| sample_shot(item, fallback, lenses))
        }
        None => brain.current_shot().map(|_| fallback),
    }
}

fn resample_live_shot(
    brain: &mut CameraBrain,
    shots: &Candidates,
    lenses: &LensTracks,
    (entity, fallback): (Entity, CameraShot),
    origins: &mut ShotOrigins3d,
) {
    let Some(shot) = live_endpoint(brain, shots, lenses, fallback) else {
        // A removed endpoint can outlive its entity until the next selection boundary.
        // Recheck the retained blend without retargeting or advancing its clock.
        if let Some(pose) = directed_pose(brain) {
            let result = origins
                .eyes
                .solve(entity, pose.translation.into(), brain.state.arm, 0.);
            origins.eyes.commit(entity, result);
            brain.state.arm = result.arm;
            brain.state.blend.constrain(|s| result.apply(s));
        }
        return;
    };
    let fallback_origin = origins.fallback(entity);
    let origin = brain.active().map_or_else(
        || fallback_origin.clone(),
        |source| ShotOrigin::new(source, &mut origins.roots),
    );
    let state = brain.blend_state_mut();
    state.set_shot_origin(origin, fallback_origin);
    adopt_shot(brain, entity, shot, &mut origins.eyes, 0., 0.);
}

pub(crate) fn refresh_active_brains(
    mut brains: BrainCameras,
    shots: Candidates,
    lenses: LensTracks,
    mut origins: ShotOrigins3d,
) {
    origins.eyes.prune_confiners();
    for (camera, binding, global, visibility, mut brain, entity) in &mut brains {
        if camera.pbr().is_some() && camera.is_active(binding, Some(visibility), false) {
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

pub(crate) fn refresh_presented_lenses(
    mut brains: BrainCameras,
    shots: Candidates,
    lenses: LensTracks,
) {
    for (camera, binding, global, visibility, mut brain, entity) in &mut brains {
        if camera.pbr().is_some()
            && camera.is_active(binding, Some(visibility), false)
            && let Some(current) = brain.current_shot()
            && let Some(shot) = live_endpoint(
                &brain,
                &shots,
                &lenses,
                lens_shot(entity, global, camera.projection, &lenses),
            )
        {
            let mut shot = shot;
            let lens = match (brain.active(), brain.state.endpoint) {
                // A virtual eye can inherit another director's presentation transform.
                // Keep the solved endpoint when a confiner or arm displaced the eye.
                (Some(source), Some(endpoint)) if shot.pose.pbr() == Some(endpoint) => shots
                    .get(source)
                    .ok()
                    .and_then(|item| lenses.sample_presented(source, item.2)),
                (Some(source), Some(endpoint)) => lenses.sample_endpoint(source, endpoint),
                (None, Some(endpoint)) if brain.is_directed_blend() => {
                    lenses.sample_endpoint(entity, endpoint)
                }
                _ => lenses.sample_presented(entity, global),
            };
            if let Some(lens) = lens {
                shot = shot.with_lens(lens);
            }
            let state = brain.blend_state_mut();
            // A zero-weight transition returns its frozen origin without invoking mix.
            // Restore the constrained eye even on that path.
            state.sample(0.0, shot, CameraShot::mix_in_progress);
            state.constrain(|optics| CameraShot {
                pose: current.pose,
                ..optics
            });
        }
    }
}

type DirectedCameras = QueryState<(
    Entity,
    &'static Camera,
    Option<&'static CameraBinding>,
    &'static InheritedVisibility,
    &'static CameraBrain,
)>;

pub(crate) fn publish_brain_poses(
    world: &mut World,
    cameras: &mut DirectedCameras,
    listeners: &mut QueryState<Entity, With<AudioListener3d>>,
    mut pending: Local<Vec<(Entity, DAffine3, bool)>>,
) -> SystemResult {
    world
        .resource_mut::<CameraPresentationPoses>()
        .clear_directors();
    let inherited = world.run_system_cached(confine_physical_eyes)?;
    world.resource_scope(
        |world, mut presentation: nara_ecs::Mut<CameraPresentationPoses>| {
            for (entity, camera, binding, visibility, brain) in cameras.iter(world) {
                if camera.pbr().is_some()
                    && camera.is_active(binding, Some(visibility), false)
                    && has_valid_spatial_ancestry(world, entity)
                    && let Some(pose) = directed_pose(brain)
                {
                    presentation.insert_director(entity, pose);
                }
            }
            publish_directed_descendants(world, &mut presentation, &mut pending, &inherited);
            world.resource_scope(|world, mut audio: nara_ecs::Mut<AudioListenerPoses3d>| {
                audio.clear();
                for entity in listeners.iter(world) {
                    if let Some(pose) = presentation.get(entity) {
                        audio.insert(entity, GlobalTransform::from_affine(pose));
                    }
                }
            });
        },
    );
    Ok(())
}

type InheritedBounds =
    nara_ecs::bevy_ecs::entity::EntityHashMap<std::sync::Arc<crate::confiner::PreparedBounds>>;
type ConfinedEyes<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Camera,
        Option<&'static CameraBinding>,
        &'static InheritedVisibility,
        &'static GlobalTransform,
        Option<&'static CameraBrain>,
        nara_ecs::Has<ChildOf>,
    ),
    With<crate::CameraConfiner>,
>;

fn confine_physical_eyes(
    cameras: ConfinedEyes,
    mut eyes: crate::controls::EyeSolver,
    mut poses: nara_ecs::ResMut<CameraPresentationPoses>,
) -> InheritedBounds {
    eyes.prune_confiners();
    let mut inherited = InheritedBounds::default();
    for (e, camera, binding, visibility, global, brain, child) in &cameras {
        if camera.pbr().is_none()
            || !camera.is_active(binding, Some(visibility), false)
            || brain.and_then(directed_pose).is_some()
        {
            continue;
        }
        // A child has no physical arm. Its final affine depends on its nearest director.
        if child {
            if let Some(bounds) = eyes.local_bounds(e) {
                inherited.insert(e, bounds);
            }
            continue;
        }
        let mut pose = global.affine();
        let eye = eyes.resolve(e, global.translation());
        if eye != global.translation() {
            pose.translation = eye.into();
            poses.insert_director(e, pose)
        }
    }
    inherited
}
fn directed_pose(brain: &CameraBrain) -> Option<Affine3A> {
    if brain.active().is_some() || brain.is_directed_blend() {
        brain
            .current_shot()
            .and_then(|shot| shot.pose.pbr())
            .filter(Affine3A::is_finite)
    } else {
        None
    }
}

fn publish_directed_descendants(
    world: &World,
    presentation: &mut CameraPresentationPoses,
    pending: &mut Vec<(Entity, DAffine3, bool)>,
    inherited: &InheritedBounds,
) {
    presentation.clear_poses();
    // Seed a canonical branch only at the highest confined child outside a directed tree.
    // Nested cameras will see their parent's resolved pose as we descend.
    for &entity in inherited.keys() {
        if !has_valid_spatial_ancestry(world, entity) {
            continue;
        }
        let mut ancestor = world.get::<ChildOf>(entity);
        while let Some(parent) = ancestor {
            let e = parent.parent();
            if presentation.get_director(e).is_some() || inherited.contains_key(&e) {
                break;
            }
            ancestor = world.get::<ChildOf>(e);
        }
        if ancestor.is_none()
            && let Some(global) = world.get::<GlobalTransform>(entity)
        {
            pending.push((entity, global.affine().as_daffine3(), true));
        }
    }
    pending.extend(
        presentation
            .director_entities()
            .map(|entity| (entity, DAffine3::IDENTITY, false)),
    );
    while let Some((entity, parent, canonical)) = pending.pop() {
        if presentation.contains_pose(entity) {
            continue;
        }
        // A nested director supplies its own world pose. Relays pass the parent's exact pose
        // through, including a disabled relay and an attachment's parent-relative affine.
        let mut pose = if let Some(shot) = presentation.get_director(entity) {
            shot.as_daffine3()
        } else if canonical {
            parent
        } else if let Some(exact) = world.get::<SpatialAffineOverride>(entity) {
            parent * exact.0
        } else if let Some(local) = world.get::<Transform>(entity) {
            parent * local.affine().as_daffine3()
        } else {
            parent
        };
        if let Some(bounds) = inherited.get(&entity) {
            let eye = pose.translation.as_vec3();
            let constrained = bounds.project_eye(eye);
            if eye != constrained {
                pose.translation = constrained.as_dvec3();
            }
        }
        let pose_f32 = pose.as_affine3a();
        if !pose_f32.is_finite() {
            continue;
        }
        presentation.insert_pose(entity, pose_f32);
        if let Some(children) = world.get::<Children>(entity) {
            pending.extend(children.iter().map(|&child| (child, pose, false)));
        }
    }
}
