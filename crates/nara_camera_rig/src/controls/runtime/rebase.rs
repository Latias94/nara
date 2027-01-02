use super::*;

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

pub(super) fn refresh_rig_eyes(
    mut cameras: Query<RigCamera, HasRig>,
    mut writes: ResMut<RigPoseWrites>,
    mut constraints: Constraints,
    #[cfg(feature = "physics-3d")] mut physics: crate::controls::spring_arm::SpringArmPhysics,
) {
    writes.0.clear();
    constraints.prune(|e| cameras.get(e).is_ok_and(|rig| rig.confiner.is_some()));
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
        if let Some(eye) = eye.filter(|eye| eye.is_finite())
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
