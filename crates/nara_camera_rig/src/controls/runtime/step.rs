use super::{checkpoint::PreparedCameraFrame, cursor::CursorGrabLeases};
#[cfg(feature = "physics-3d")]
use crate::SpringArmCollision3d;
use crate::{
    CameraBrain, CameraConfiner, CameraFollowTarget, CameraLens, FlyCamera3d, OrbitCamera3d,
    OrbitCameraState3d, RigDiagnostics, RigIssue, SpringArm3d, SpringArmState3d, TelephotoRig,
    confiner::Constraints,
    controls::{spring_arm::ArmGoal, telephoto::TelephotoState},
    director::{publish_brain_poses, refresh_active_brains, refresh_presented_lenses},
    input::{CameraInput, CameraInputTarget},
    schema_values::PoseEntity3d,
};
use nara_app::{FixedTime, RealTime, VirtualTime};
use nara_core::Vec3;
use nara_ecs::{
    ChildOf, Commands, DetectChangesMut, Entity, Has, Or, Query, Res, ResMut, Resource,
    SystemParam, With, Without, World,
    bevy_ecs::{self, query::QueryData},
};
use nara_render_data::{Camera, CameraBinding};
use nara_scene::spatial::{
    GlobalTransform, InheritedVisibility, SpatialRoots, Transform, propagate_dirty_entities,
};
use nara_scene::{SceneManager, SceneMember, WorldOriginRebaseEvent, WorldOriginRebasePoses3d};
use nara_window::{CursorOptions, PrimaryWindowId, Window};

#[derive(Default, Resource)]
pub(super) struct RigPoseWrites(Vec<Entity>);

pub(super) fn propagate_rig_poses(world: &mut World) -> nara_ecs::SystemResult {
    world.resource_scope(|world, writes: nara_ecs::Mut<RigPoseWrites>| {
        propagate_dirty_entities(world, &writes.0)
    })
}

type TargetlessOrbits<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut OrbitCamera3d,
        Option<&'static mut OrbitCameraState3d>,
        Option<&'static SpringArm3d>,
    ),
    (
        Without<CameraFollowTarget>,
        nara_ecs::Allow<nara_ecs::Disabled>,
    ),
>;

pub(super) fn rebase_orbit_focus(
    mut orbits: TargetlessOrbits,
    mut roots: SpatialRoots,
    event: Res<WorldOriginRebaseEvent>,
) {
    for (entity, mut settings, state, arm) in &mut orbits {
        if !roots.is_exempt(entity)
            && settings.target.is_none()
            && arm.is_none_or(|arm| arm.target.is_none())
        {
            settings.focus -= event.delta;
            if let Some(mut state) = state {
                state.rebase(|point| point - event.delta);
            }
        }
    }
}

pub(super) fn rebase_rig_state(
    mut teles: Query<
        &mut TelephotoState,
        (With<TelephotoRig>, nara_ecs::Allow<nara_ecs::Disabled>),
    >,
    mut springs: Query<(Entity, &mut SpringArmState3d), nara_ecs::Allow<nara_ecs::Disabled>>,
    mut orbits: Query<(Entity, &mut OrbitCameraState3d), nara_ecs::Allow<nara_ecs::Disabled>>,
    mut roots: SpatialRoots,
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
) {
    for mut state in &mut teles {
        state.rebase(&poses, event.delta);
    }
    for (entity, mut spring) in &mut springs {
        let anonymous_shift = if roots.is_exempt(entity) {
            Vec3::ZERO
        } else {
            -event.delta
        };
        let fallback = if spring.target_exempt {
            Vec3::ZERO
        } else {
            -event.delta
        };
        spring.rebase(|target, point| {
            if target == entity {
                point + anonymous_shift
            } else {
                poses.translate_position(target, point, fallback)
            }
        });
    }
    for (entity, mut orbit) in &mut orbits {
        let fallback = if orbit.target_exempt {
            Vec3::ZERO
        } else {
            -event.delta
        };
        orbit.rebase_target(|target, point| {
            if target == entity {
                point
            } else {
                poses.translate_position(target, point, fallback)
            }
        });
    }
}

pub(super) fn refresh_rebased_rigs(world: &mut World) -> nara_ecs::SystemResult {
    // The rebase schedule includes disabled rigs for cache maintenance. Eye publication uses
    // the normal camera filters and the physics state already moved by the earlier handler.
    world.run_system_cached(refresh_rig_eyes)?;
    propagate_rig_poses(world)
}

fn refresh_rig_eyes(
    mut cameras: Query<RigCamera, HasRig>,
    mut writes: ResMut<RigPoseWrites>,
    mut constraints: Constraints,
    #[cfg(feature = "physics-3d")] mut physics: crate::controls::spring_arm::SpringArmPhysics,
) {
    writes.0.clear();
    for rig in &mut cameras {
        if !rig_is_active(&rig) || rig.fly.is_some() {
            continue;
        }
        let bounds = constraints.local(rig.entity, rig.confiner);
        let eye = if let Some((settings, mut spring)) = rig.spring {
            let eye = spring.refresh_eye(
                settings,
                #[cfg(feature = "physics-3d")]
                &mut physics,
                #[cfg(feature = "physics-3d")]
                rig.collision.copied().unwrap_or_default(),
            );
            if let Some(bounds) = bounds {
                spring.confine(&bounds).map(|(eye, conflict)| {
                    if conflict && !rig.brain {
                        constraints
                            .diagnostics
                            .report(rig.entity, RigIssue::ConfinerCollisionConflict)
                    }
                    eye
                })
            } else {
                eye
            }
        } else {
            rig.tele
                .and_then(|(_, state)| state.target.map(|_| state.eye()))
                .or_else(|| {
                    rig.orbit
                        .zip(rig.orbit_state)
                        .and_then(|(_, state)| state.eye())
                })
                .map(|p| bounds.as_ref().map_or(p, |b| b.project_eye(p)))
        };
        if let Some(eye) = eye
            && rig
                .pose
                .map_unchanged(|pose| &mut pose.translation)
                .set_if_neq(eye)
        {
            writes.0.push(rig.entity);
        }
    }
}

pub(super) fn refresh_rebased_camera_frame(world: &mut World) -> nara_ecs::SystemResult {
    world.run_system_cached(refresh_active_brains)?;
    world.run_system_cached::<(), _, _>(publish_brain_poses)?;
    world.run_system_cached(refresh_presented_lenses)?;
    Ok(())
}

pub(super) fn has_rigs_or_leases(rigs: Query<(), HasRig>, leases: Res<CursorGrabLeases>) -> bool {
    !rigs.is_empty() || !leases.is_empty()
}

// A paused edit may go directly to Extract. Recover before camera validation consumes it.
pub(super) fn restore_telephoto_projection(
    mut rigs: Query<RigCamera, With<TelephotoRig>>,
    now: Res<RealTime>,
    mut diagnostics: ResMut<RigDiagnostics>,
) {
    for rig in &mut rigs {
        if !rig_is_active(&rig) || rig.lens || rig.fly.is_some() || rig.orbit.is_some() {
            continue;
        }
        if let (Some(mut camera), Some((settings, mut state))) = (rig.camera, rig.tele) {
            let mut proposed = *camera;
            if !state.update_projection(settings, &mut proposed) {
                state.rejected_frame = Some(now.frame);
                diagnostics.report(rig.entity, RigIssue::InvalidTelephoto);
            }
            camera.set_if_neq(proposed);
        }
    }
}

pub(super) fn maintain_rig_state(
    mut commands: Commands,
    orbits: Query<Entity, (With<OrbitCamera3d>, Without<OrbitCameraState3d>)>,
    arms: Query<Entity, (With<SpringArm3d>, Without<SpringArmState3d>)>,
    old_arms: Query<Entity, (Without<SpringArm3d>, With<SpringArmState3d>)>,
) {
    for entity in &orbits {
        commands
            .entity(entity)
            .try_insert(OrbitCameraState3d::default());
    }
    for entity in &arms {
        commands
            .entity(entity)
            .try_insert(SpringArmState3d::default());
    }
    for entity in &old_arms {
        commands.entity(entity).try_remove::<SpringArmState3d>();
    }
}

#[derive(QueryData)]
#[query_data(mutable)]
pub(super) struct RigCamera {
    entity: Entity,
    camera: Option<&'static mut Camera>,
    binding: Option<&'static CameraBinding>,
    lens: Has<CameraLens>,
    brain: Has<CameraBrain>,
    confiner: Option<&'static CameraConfiner>,
    tele: Option<(&'static TelephotoRig, &'static mut TelephotoState)>,
    visibility: Option<&'static InheritedVisibility>,
    child: Has<ChildOf>,
    pose: &'static mut Transform,
    fly: Option<&'static mut FlyCamera3d>,
    orbit: Option<&'static OrbitCamera3d>,
    orbit_state: Option<&'static mut OrbitCameraState3d>,
    spring: Option<(&'static SpringArm3d, &'static mut SpringArmState3d)>,
    target: Option<&'static CameraFollowTarget>,
    input_target: Option<&'static CameraInputTarget>,
    scene: Option<&'static SceneMember>,
    #[cfg(feature = "physics-3d")]
    collision: Option<&'static SpringArmCollision3d>,
}

type HasRig = Or<(
    With<TelephotoRig>,
    With<FlyCamera3d>,
    With<OrbitCamera3d>,
    With<SpringArm3d>,
    With<OrbitCameraState3d>,
    With<SpringArmState3d>,
)>;

#[derive(SystemParam)]
pub(super) struct RigFrame<'w, 's> {
    input: CameraInput<'w, 's>,
    now: Res<'w, RealTime>,
    constraints: Constraints<'w, 's>,
    primary: Option<Res<'w, PrimaryWindowId>>,
    windows: Query<'w, 's, (Entity, &'static Window, &'static mut CursorOptions)>,
    cursor_leases: ResMut<'w, CursorGrabLeases>,
    writes: ResMut<'w, RigPoseWrites>,
    #[cfg(feature = "physics-3d")]
    physics: crate::controls::spring_arm::SpringArmPhysics<'w, 's>,
    world_poses: Query<'w, 's, &'static GlobalTransform>,
    cameras: Query<'w, 's, RigCamera, HasRig>,
    scenes: Option<Res<'w, SceneManager>>,
    commands: Commands<'w, 's>,
}

pub(super) fn advance_frame_rigs(
    frame: RigFrame,
    time: Res<VirtualTime>,
    now: Res<RealTime>,
    prepared: Res<PreparedCameraFrame>,
) {
    let resample = prepared.0 == Some(now.frame);
    advance_rigs(
        frame,
        if resample { 0. } else { time.delta_seconds() },
        resample,
    );
}

pub(super) fn advance_fixed_rigs(frame: RigFrame, time: Res<FixedTime>) {
    advance_rigs(frame, time.delta().as_secs_f32(), false);
}

fn rig_is_active(rig: &RigCameraItem<'_, '_>) -> bool {
    !rig.child
        && rig.camera.as_deref().is_some_and(|camera| {
            camera.pbr().is_some() && camera.is_active(rig.binding, rig.visibility, false)
        })
        && rig.visibility.is_some_and(|visibility| visibility.get())
}

fn advance_rigs(mut frame: RigFrame, seconds: f32, resample: bool) {
    let primary = frame.primary.as_ref().map(|primary| primary.0);
    frame.writes.0.clear();
    if !resample {
        frame.cursor_leases.begin();
    }
    for mut rig in &mut frame.cameras {
        let active = rig_is_active(&rig);
        if resample && (!active || rig.fly.is_some()) {
            continue;
        }
        let window_id = rig
            .camera
            .as_deref()
            .and_then(|camera| camera.target.window_id(primary));
        let input_target = |seat| {
            let window = window_id?;
            match rig.input_target.copied() {
                Some(target) => (target.window_id() == window).then_some(target),
                None => Some(CameraInputTarget::window(window, seat?)),
            }
        };
        let target_position = |target| {
            (target != rig.entity)
                .then(|| frame.world_poses.get(target).ok())
                .flatten()
                .map(GlobalTransform::translation)
        };
        let resolve_target = |target: Option<PoseEntity3d>| {
            rig.target.map(|target| target.0).or_else(|| {
                let target = target?;
                if let Some(uuid) = target.scene {
                    frame
                        .scenes
                        .as_deref()?
                        .entities(rig.scene?.0)?
                        .get(&uuid)
                        .copied()
                } else {
                    target.live_entity()
                }
            })
        };
        let mut next = *rig.pose;
        if rig.orbit.is_none() && rig.orbit_state.is_some() {
            frame
                .commands
                .entity(rig.entity)
                .try_remove::<OrbitCameraState3d>();
        }
        let bounds = frame.constraints.local(rig.entity, rig.confiner);
        let mut arm = rig.spring;
        let wants_grab = if let Some((tele, mut state)) = rig.tele {
            if rig.lens || rig.fly.is_some() || rig.orbit.is_some() {
                frame
                    .constraints
                    .diagnostics
                    .report(rig.entity, RigIssue::TelephotoConflict);
                continue;
            }
            if !active {
                continue;
            }
            let Some(camera) = rig.camera.as_mut() else {
                continue;
            };
            if state.rejected_frame == Some(frame.now.frame) {
                continue;
            }
            let mut proposed = **camera;
            let valid = state.update_projection(tele, &mut proposed);
            camera.set_if_neq(proposed);
            if !valid {
                state.rejected_frame = Some(frame.now.frame);
                frame
                    .constraints
                    .diagnostics
                    .report(rig.entity, RigIssue::InvalidTelephoto);
                continue;
            }
            let target = rig.target.map(|t| t.0).or_else(|| {
                frame
                    .scenes
                    .as_deref()?
                    .entities(rig.scene?.0)?
                    .get(&tele.target?)
                    .copied()
            });
            if let Some(target) = target
                && let Some(position) = target_position(target).filter(|v| v.is_finite())
            {
                state.exempt = frame.constraints.roots.is_exempt(target);
                let Some(goal) = state.advance(tele, target, position, seconds) else {
                    continue;
                };
                if let Some((settings, spring)) = arm.as_mut() {
                    let settings = SpringArm3d {
                        pivot_offset: Vec3::ZERO,
                        follow_damping: 0.,
                        max_lag_distance: None,
                        ..**settings
                    };
                    spring.advance(
                        &settings,
                        &mut next,
                        goal,
                        seconds,
                        #[cfg(feature = "physics-3d")]
                        &mut frame.physics,
                        #[cfg(feature = "physics-3d")]
                        rig.collision.copied().unwrap_or_default(),
                    );
                } else {
                    next.translation = state.eye();
                    next.rotation = goal.rotation
                }
            } else {
                state.target = None;
                continue;
            }
            false
        } else {
            match (rig.fly, rig.orbit.zip(rig.orbit_state), arm.as_mut()) {
                (Some(mut fly), None, None) if active => {
                    let target = input_target(fly.input_seat);
                    let (command, wheel) = fly.sample_controls(&frame.input, target);
                    if seconds > 0.0 {
                        fly.advance(&mut next, command, wheel, seconds);
                    }
                    fly.wants_cursor_grab()
                }
                (None, Some((settings, mut orbit)), spring) if active => {
                    let controls = if resample {
                        Default::default()
                    } else {
                        orbit.controls(&frame.input, input_target(settings.input_seat))
                    };
                    let authored_target = settings.target.or_else(|| spring.as_ref()?.0.target);
                    let target = if authored_target.is_none() && rig.target.is_none() {
                        Some((rig.entity, Vec3::ZERO))
                    } else {
                        resolve_target(authored_target)
                            .and_then(|target| Some((target, target_position(target)?)))
                    };
                    if let Some((target, origin)) = target
                        && (!resample || orbit.target_changed(target, origin))
                    {
                        let controls = if seconds > 0.0 {
                            controls
                        } else {
                            Default::default()
                        };
                        if let Some(shot) =
                            orbit.advance(settings, (target, origin), controls, seconds)
                        {
                            orbit.target_exempt = frame.constraints.roots.is_exempt(target);
                            if let Some((settings, spring)) = spring {
                                spring.advance(
                                    settings,
                                    &mut next,
                                    ArmGoal {
                                        target,
                                        pivot: shot.pivot,
                                        offset: shot.offset,
                                        rotation: shot.rotation,
                                    },
                                    seconds,
                                    #[cfg(feature = "physics-3d")]
                                    &mut frame.physics,
                                    #[cfg(feature = "physics-3d")]
                                    rig.collision.copied().unwrap_or_default(),
                                );
                            } else {
                                next.translation = shot.pivot + shot.offset;
                                next.rotation = shot.rotation;
                            }
                        }
                    }
                    settings.grab_cursor_on_drag && orbit.wants_cursor_grab()
                }
                (None, None, Some((settings, spring))) if active => {
                    if let Some(target) = resolve_target(settings.target)
                        && let Some(position) = target_position(target)
                        && (!resample || spring.target_changed(target, position))
                    {
                        spring.advance(
                            settings,
                            &mut next,
                            ArmGoal::aim(target, position, settings.offset),
                            seconds,
                            #[cfg(feature = "physics-3d")]
                            &mut frame.physics,
                            #[cfg(feature = "physics-3d")]
                            rig.collision.copied().unwrap_or_default(),
                        );
                    }
                    false
                }
                (fly, orbit, _) => {
                    if let Some(mut fly) = fly {
                        let _ = fly.sample_controls(&frame.input, None);
                        fly.reset_motion();
                    }
                    if let Some((_, mut orbit)) = orbit {
                        orbit.controls(&frame.input, None);
                    }
                    false
                }
            }
        };
        if let Some((_, spring)) = arm.as_mut()
            && let Some(target) = spring.target()
            && frame.world_poses.contains(target)
        {
            spring.target_exempt = frame.constraints.roots.is_exempt(target);
        }
        if active && let Some(bounds) = bounds.as_ref() {
            if let Some((_, mut spring)) = arm {
                if let Some((eye, conflict)) = spring.confine(bounds) {
                    next.translation = eye;
                    if conflict && !rig.brain {
                        frame
                            .constraints
                            .diagnostics
                            .report(rig.entity, RigIssue::ConfinerCollisionConflict)
                    }
                }
            } else {
                next.translation = bounds.project_eye(next.translation)
            }
        }
        if wants_grab
            && seconds > 0.0
            && let Some(window_id) = window_id
            && let Some((window_entity, _, cursor)) = frame
                .windows
                .iter()
                .find(|(_, window, _)| window.id == window_id)
        {
            frame
                .cursor_leases
                .acquire(window_entity, cursor, rig.entity);
        }
        if rig.pose.set_if_neq(next) {
            frame.writes.0.push(rig.entity);
        }
    }
    if resample {
        return;
    }
    frame.cursor_leases.finish(&mut frame.windows);
}
