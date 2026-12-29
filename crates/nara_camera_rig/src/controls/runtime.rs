#[cfg(feature = "physics-3d")]
use super::SpringArmCollision3d;
use crate::{
    CameraBrain, CameraLens, CameraPresentationPoses, CameraShake, CameraShakeState, FlyCamera3d,
    OrbitCamera3d, OrbitCameraState3d, SpringArm3d, SpringArmState3d,
    controls::spring_arm::ArmGoal,
    director::{
        advance_camera_frame, commit_camera_history, publish_brain_poses,
        queue_fixed_timeline_cuts, rebase_brains, refresh_active_brains, refresh_presented_lenses,
        resample_active_brains, resample_camera_frame,
    },
    optics::{sync_lens_dof, sync_lens_projection},
    shake,
};

use std::{collections::HashMap, f32::consts::FRAC_PI_2};

use super::telephoto::TelephotoState;
use crate::{
    CameraConfiner, CameraFollowTarget, TelephotoRig, confiner::Constraints, follow,
    schema_values::PoseEntity3d,
};
use nara_app::{
    App, CoreStage, FixedTime, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RealTime, VirtualTime,
};
use nara_core::{Quat, Vec3};
use nara_ecs::{
    ChildOf, Commands, DetectChangesMut, Entity, Has, IntoScheduleConfigs, Or, Query, Res, ResMut,
    Resource, SystemParam, With, Without, World,
    bevy_ecs::{self, entity::EntityHashSet, query::QueryData},
};
use nara_input::INPUT_PLUGIN_ID;
use nara_scene::spatial::{
    GlobalTransform, InheritedVisibility, OriginRebaseHandlerSet, SpatialExtractSet,
    SpatialFixedSet, SpatialRoots, SpatialSet, Transform, propagate_dirty_entities,
};
use nara_scene::{
    SceneManager, SceneMember, WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
};
use nara_window::{CursorGrabMode, CursorOptions, PrimaryWindowId, Window};

use crate::{
    exact_step,
    input::{CameraInput, CameraInputTarget},
};

use crate::{RigDiagnostics, RigIssue};
use nara_render_data::{Camera, CameraBinding, CameraPipelines, CameraShotOverrides, ShotOverride};
use nara_render_frame::view_values::CameraCanvasSet;
/// Installs the stock camera controller systems. Add a rig alongside [`Camera`] on a scene
/// root. Combine [`OrbitCamera3d`] with [`SpringArm3d`] to damp and sweep the orbit's desired
/// view. In this configuration the orbit owns angles and distance, the arm adds its pivot
/// offset and collision response, and the orbit's authored target takes precedence.
///
/// Enabled, visible rigs advance once per elapsed frame or exact fixed step. Wheel zoom requires
/// a known logical pointer position.
/// Follow targets should be written before the corresponding scene spatial propagation.
/// Stock fly and orbit controls see only the selected seat's unconsumed input in the target window.
/// Use [`CameraInputTarget::viewport`] when rigs share a window and seat.
/// [`CameraBrain`] directs the presentation pose of cameras and their descendants. The rig
/// supplies its fallback pose. [`CameraShake`] offsets the extracted view.
#[derive(Clone, Copy, Debug, Default)]
pub struct CameraRigPlugin;

/// Stable ID for the unified camera controller plugin.
pub const CAMERA_RIG_PLUGIN_ID: PluginId = PluginId::new("nara.camera-rig");

impl Plugin for CameraRigPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(CAMERA_RIG_PLUGIN_ID, PluginCategory::Render)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[
                    INPUT_PLUGIN_ID,
                    nara_scene::spatial::SPATIAL_PLUGIN_ID,
                    // Mixed builds also support PBR-only apps. The installed pipeline mask
                    // rejects Flat activation when no Flat producer has been installed.
                    #[cfg(all(feature = "2d", not(feature = "3d")))]
                    PluginId::new("nara.flat-views"),
                ]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        crate::input::install(app)?;
        nara_render_data::install_camera_preparation(app)?;
        #[cfg(feature = "3d")]
        {
            nara_render_frame::CanvasCandidate::install(app)?;
            nara_render_data_3d::install_pbr_view_extraction(app)?;
            app.init_resource::<crate::ViewOcclusionFades3d>()?
                .init_resource::<crate::occlusion::ManagedCameras>()?;
        }
        // A renderer normally places the shared view merge after the override producers.
        #[cfg(not(any(feature = "2d", feature = "3d")))]
        app.configure_sets(
            CoreStage::Extract,
            nara_render_frame::view::RenderExtractSet::Views.in_set(SpatialExtractSet::MergeViews),
        )?;
        follow::install_follow(app)?;
        app.init_resource::<crate::ResolvedCameraLenses>()?;
        app.init_resource::<RigDiagnostics>()?
            .init_resource::<crate::ViewVolumeObservers>()?;
        app.register_required_components::<OrbitCamera3d, OrbitCameraState3d>(
            CAMERA_RIG_PLUGIN_ID,
        )?;
        app.register_required_components::<SpringArm3d, SpringArmState3d>(CAMERA_RIG_PLUGIN_ID)?;
        app.init_resource::<CursorGrabLeases>()?;
        app.init_resource::<RigPoseWrites>()?;
        app.init_resource::<PreparedCameraFrame>()?
            .register_presentation_resource_checkpoint::<PreparedCameraFrame>()?;
        app.init_resource::<CameraPresentationPoses>()?;
        app.init_resource::<nara_scene::spatial::AudioListenerPoses3d>()?;
        shake::install(app)?;
        #[cfg(feature = "3d")]
        let pbr = nara_render_frame::PbrViewSet::PrepareOverrides;
        #[cfg(not(feature = "3d"))]
        let pbr = SpatialExtractSet::PbrViews;
        // Feature unification can enable 2D in a PBR-only app without FlatViewPlugin.
        let flat = follow::prepare_flat.in_set(SpatialExtractSet::FlatViews);
        #[cfg(feature = "2d")]
        let flat = flat.in_set(nara_render_frame::FlatViewSet::PrepareOverrides);
        app.add_systems(CoreStage::First, clear_diagnostics)?
            .add_systems(
                CoreStage::Extract,
                crate::volumes::publish_weights.in_set(nara_render_data::AtmosphereSet::Weights),
            )?
            .add_systems(CoreStage::Extract, flat)?
            .add_systems(
                CoreStage::Extract,
                (require_pipelines, restore_telephoto_projection)
                    .chain()
                    .after(SpatialSet::ExtractPropagate)
                    .before(CameraCanvasSet::Collect),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (
                    require_pipelines,
                    follow::advance_fixed_controls.run_if(exact_step),
                )
                    .chain()
                    .in_set(SpatialFixedSet::CameraControls),
            )?
            .add_systems(
                WorldOriginRebase,
                (
                    require_pipelines,
                    follow::rebase_tracking,
                    rebase_orbit_focus,
                    rebase_rig_state,
                    refresh_rebased_rigs,
                    rebase_brains,
                    refresh_rebased_camera_frame,
                )
                    .chain()
                    .in_set(OriginRebaseHandlerSet::Cameras),
            )?
            .add_systems(
                CoreStage::PostUpdate,
                (
                    (
                        require_pipelines,
                        follow::ensure_rig_state,
                        follow::advance_frame_controls,
                        maintain_rig_state,
                        advance_frame_rigs,
                        propagate_rig_poses,
                    )
                        .chain()
                        .in_set(SpatialSet::CameraRig),
                    (
                        require_pipelines,
                        check_brains,
                        advance_camera_frame,
                        publish_brain_poses,
                        refresh_presented_lenses,
                        mark_camera_frame_prepared,
                    )
                        .chain()
                        .in_set(SpatialSet::CameraBrain),
                ),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (
                    require_pipelines,
                    (maintain_rig_state, advance_fixed_rigs, propagate_rig_poses)
                        .chain()
                        .run_if(exact_step)
                        .run_if(has_rigs_or_leases),
                    check_brains,
                    sync_lens_projection,
                    queue_fixed_timeline_cuts,
                    resample_active_brains::<false>.run_if(has_brains),
                    publish_brain_poses,
                    refresh_presented_lenses,
                    #[cfg(feature = "3d")]
                    crate::occlusion::update_fades.run_if(exact_step),
                    mark_camera_frame_prepared.run_if(exact_step),
                )
                    .chain()
                    .in_set(SpatialFixedSet::CameraSolve),
            )?
            .add_systems(
                CoreStage::Extract,
                (
                    check_brains,
                    follow::ensure_rig_state,
                    follow::advance_frame_controls,
                    maintain_rig_state,
                )
                    .chain()
                    .after(CameraCanvasSet::Resolve)
                    .before(SpatialExtractSet::Sky),
            )?
            .add_systems(
                CoreStage::Extract,
                (advance_frame_rigs, propagate_rig_poses)
                    .chain()
                    .after(maintain_rig_state)
                    .after(SpatialSet::ExtractPropagate)
                    .before(SpatialExtractSet::Sky),
            )?
            .add_systems(
                CoreStage::Extract,
                (
                    advance_unprepared_camera_frame,
                    commit_camera_history,
                    publish_brain_poses,
                    refresh_presented_lenses,
                    shake::maintain_shake_state,
                    sync_lens_dof,
                    #[cfg(feature = "3d")]
                    publish_pbr_lenses,
                    prepare_overrides,
                    #[cfg(feature = "3d")]
                    crate::occlusion::update_fades,
                    mark_camera_frame_prepared,
                )
                    .chain()
                    .in_set(pbr),
            )?;
        crate::register(app)
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        // All build hooks (including the strict publisher) precede finish, even
        // when the application installs the timeline after the camera plugin.
        if app
            .world()
            .contains_resource::<nara_animation::timeline::TimelineOutputs>()
        {
            app.on_fixed_commit(crate::director::commit_strict_cuts);
        }
        Ok(())
    }
}

#[cfg(feature = "3d")]
fn publish_pbr_lenses(
    resolved: Res<crate::ResolvedCameraLenses>,
    mut active: ResMut<nara_render_data_3d::ActiveCameraLenses>,
) {
    active.0.extend(resolved.iter_dof());
}

#[derive(Default, Resource)]
struct PreparedCameraFrame(Option<u64>);

// The frame and its directors are reversible presentation state. They have no
// simulation owners or values to contribute to the fixed digest.
impl nara_app::FixedResourceCheckpoint for PreparedCameraFrame {
    const KEY: &'static str = "camera-rig.presentation";

    fn encode(&self, _: &World, _: &mut nara_app::FixedBytes<'_>) {}

    fn capture(
        &self,
        world: &World,
    ) -> Result<nara_app::FixedCapturedResource, nara_app::FixedCheckpointError> {
        type All = nara_ecs::Allow<nara_ecs::Disabled>;
        let frame = self.0;
        let mut saved = HashMap::new();
        if let Some(mut query) = world.try_query_filtered::<(Entity, &CameraBrain), All>() {
            saved.extend(query.iter(world).map(|(e, brain)| (e, brain.checkpoint())));
        }
        Ok(nara_app::FixedCapturedResource {
            preflight: None,
            restore: Box::new(move |world, phase| {
                if phase == nara_app::FixedRestorePhase::Finalize {
                    world.resource_mut::<PreparedCameraFrame>().0 = frame;
                    // Camera lifetimes belong to the host. Clear newly created directors
                    // without resurrecting any cameras removed since the snapshot.
                    for (entity, mut brain, physical, binding, visibility, disabled) in world
                        .query_filtered::<(
                            Entity,
                            &mut CameraBrain,
                            Option<(&Camera, &nara_render_frame::CameraViewIdentity<Camera>)>,
                            Option<&CameraBinding>,
                            Option<&InheritedVisibility>,
                            Has<nara_ecs::Disabled>,
                        ), All>()
                        .iter_mut(world)
                    {
                        if let Some(state) = saved.get(&entity)
                            && let Some((camera, identity)) = physical
                            && CameraBrain::matches_camera(state, camera, identity.incarnation())
                            && camera.is_active(binding, visibility, disabled)
                        {
                            brain.restore_checkpoint(state);
                        } else {
                            brain.unbind_camera();
                        }
                    }
                    // Listeners and descendants must immediately stop observing an
                    // abandoned branch, even before another tick or display frame.
                    world
                        .run_system_cached::<(), _, _>(publish_brain_poses)
                        .map_err(
                            |_| nara_app::FixedCheckpointError::ResourceRestoreMismatch {
                                resource: Self::KEY,
                                reason: "could not republish camera poses",
                            },
                        )?;
                }
                Ok(())
            }),
        })
    }
}

fn mark_camera_frame_prepared(now: Res<RealTime>, mut frame: ResMut<PreparedCameraFrame>) {
    frame.0 = Some(now.frame);
}

fn has_brains(brains: Query<(), With<CameraBrain>>) -> bool {
    !brains.is_empty()
}

#[derive(Default, Resource)]
struct RigPoseWrites(Vec<Entity>);

fn propagate_rig_poses(world: &mut World) -> nara_ecs::SystemResult {
    world.resource_scope(|world, writes: nara_ecs::Mut<RigPoseWrites>| {
        propagate_dirty_entities(world, &writes.0)
    })
}

fn advance_unprepared_camera_frame(world: &mut World) -> nara_ecs::SystemResult {
    if world.resource::<PreparedCameraFrame>().0 == Some(world.resource::<RealTime>().frame) {
        resample_camera_frame(world)
    } else {
        advance_camera_frame(world)
    }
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

fn rebase_orbit_focus(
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

fn rebase_rig_state(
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

fn refresh_rebased_rigs(world: &mut World) -> nara_ecs::SystemResult {
    // The rebase schedule includes disabled rigs for cache maintenance. Eye publication uses
    // the normal camera filters and the physics state already moved by the earlier handler.
    world.run_system_cached(refresh_rig_eyes)?;
    propagate_rig_poses(world)
}

fn refresh_rig_eyes(
    mut cameras: Query<RigCamera, HasRig>,
    mut writes: ResMut<RigPoseWrites>,
    mut constraints: Constraints,
    #[cfg(feature = "physics-3d")] mut physics: super::spring_arm::SpringArmPhysics,
) {
    writes.0.clear();
    for rig in &mut cameras {
        if !rig_is_active(&rig) || rig.fly.is_some() {
            continue;
        }
        let bounds = constraints.local(rig.entity, rig.confiner, false);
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

fn refresh_rebased_camera_frame(world: &mut World) -> nara_ecs::SystemResult {
    world.run_system_cached(refresh_active_brains)?;
    world.run_system_cached::<(), _, _>(publish_brain_poses)?;
    world.run_system_cached(refresh_presented_lenses)?;
    Ok(())
}

/// The brain supplies the unshaken presentation pose. Shake is sampled once for the view.
#[derive(SystemParam)]
struct CameraEffects3d<'w, 's> {
    time: Res<'w, VirtualTime>,
    now: Res<'w, RealTime>,
    brains: Query<'w, 's, &'static CameraBrain>,
    presentation: Res<'w, CameraPresentationPoses>,
    shakes: Query<'w, 's, (&'static CameraShake, &'static mut CameraShakeState)>,
}

fn prepare_overrides(
    mut effects: CameraEffects3d,
    mut eyes: super::EyeSolver,
    cameras: Query<(
        Entity,
        &Camera,
        &GlobalTransform,
        Option<&CameraBinding>,
        &InheritedVisibility,
    )>,
    mut overrides: ResMut<CameraShotOverrides>,
) {
    for (entity, camera, global, binding, visible) in &cameras {
        if camera.pbr().is_none() || !camera.is_active(binding, Some(visible), false) {
            continue;
        }
        let projection = effects
            .brains
            .get(entity)
            .ok()
            .and_then(CameraBrain::current_shot)
            .map(|shot| shot.projection);
        let mut offset = effects
            .shakes
            .get_mut(entity)
            .ok()
            .and_then(|(settings, mut state)| {
                state.sample_frame(settings, effects.now.frame, &effects.time)
            });
        let presented = effects.presentation.get(entity);
        if let Some(local) = offset.as_mut()
            && local.w_axis.truncate() != Vec3::ZERO
        {
            let world = presented.unwrap_or_else(|| global.affine());
            let shaken = world.transform_point3(local.w_axis.truncate());
            let eye = eyes.resolve(entity, shaken);
            if eye != shaken {
                let basis = world.matrix3;
                let det = basis.determinant();
                let volume = basis.x_axis.length() * basis.y_axis.length() * basis.z_axis.length();
                let corrected = (det.is_finite() && det.abs() > 1e-6 * volume)
                    .then(|| world.inverse())
                    .filter(|inverse| inverse.is_finite())
                    .map(|inverse| inverse.transform_point3(eye))
                    .filter(|point| point.is_finite())
                    .unwrap_or(Vec3::ZERO);
                local.w_axis = corrected.extend(1.);
            }
        }
        if projection.is_some() || offset.is_some() || presented.is_some() {
            overrides.insert(
                entity,
                ShotOverride::Pbr {
                    world_from_camera: presented.map_or_else(|| global.matrix(), Into::into),
                    projection: projection.unwrap_or(camera.projection),
                    local_offset: offset,
                },
            );
        }
    }
}

fn has_rigs_or_leases(rigs: Query<(), HasRig>, leases: Res<CursorGrabLeases>) -> bool {
    !rigs.is_empty() || !leases.0.is_empty()
}

// Runtime-only tools can evaluate both pipelines without installing view producers.
fn require_pipelines(
    installed: Option<Res<CameraPipelines>>,
    cameras: Query<(
        &Camera,
        Option<&CameraBinding>,
        Option<&InheritedVisibility>,
    )>,
) -> nara_ecs::SystemResult {
    #[cfg(not(any(feature = "2d", feature = "3d")))]
    if installed.is_none() {
        return Ok(());
    }
    let empty = CameraPipelines::default();
    let pipelines = installed.as_deref().unwrap_or(&empty);
    for (camera, binding, visibility) in &cameras {
        if camera.is_active(binding, visibility, false) {
            pipelines
                .require(camera.kind())
                .map_err(bevy_ecs::error::BevyError::error)?;
        }
    }
    Ok(())
}

// A paused edit may go directly to Extract. Recover before camera validation consumes it.
fn restore_telephoto_projection(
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

fn clear_diagnostics(mut diagnostics: ResMut<RigDiagnostics>) {
    diagnostics.0.clear();
}
type BrainBindings<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut CameraBrain,
        Option<(
            &'static Camera,
            &'static nara_render_frame::CameraViewIdentity<Camera>,
        )>,
    ),
>;

fn check_brains(mut brains: BrainBindings, mut diagnostics: ResMut<RigDiagnostics>) {
    for (e, mut brain, physical) in &mut brains {
        if let Some((camera, identity)) = physical {
            brain.bind_camera(camera, identity.incarnation());
        } else {
            brain.unbind_camera();
            diagnostics.report(e, RigIssue::MissingPhysicalCamera);
        }
    }
}
fn maintain_rig_state(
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
struct RigCamera {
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
struct RigFrame<'w, 's> {
    input: CameraInput<'w, 's>,
    now: Res<'w, RealTime>,
    constraints: Constraints<'w, 's>,
    primary: Option<Res<'w, PrimaryWindowId>>,
    windows: Query<'w, 's, (Entity, &'static Window, &'static mut CursorOptions)>,
    cursor_leases: ResMut<'w, CursorGrabLeases>,
    writes: ResMut<'w, RigPoseWrites>,
    #[cfg(feature = "physics-3d")]
    physics: super::spring_arm::SpringArmPhysics<'w, 's>,
    world_poses: Query<'w, 's, &'static GlobalTransform>,
    cameras: Query<'w, 's, RigCamera, HasRig>,
    scenes: Option<Res<'w, SceneManager>>,
    commands: Commands<'w, 's>,
}

#[derive(Default, Resource)]
struct CursorGrabLeases(HashMap<Entity, CursorGrabLease>);

struct CursorGrabLease {
    original_visible: bool,
    original_grab: CursorGrabMode,
    active_holders: EntityHashSet,
}

fn advance_frame_rigs(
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

fn advance_fixed_rigs(frame: RigFrame, time: Res<FixedTime>) {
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
        for lease in frame.cursor_leases.0.values_mut() {
            lease.active_holders.clear();
        }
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
        let bounds = frame.constraints.local(rig.entity, rig.confiner, false);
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
                let goal = state.advance(tele, target, position, seconds);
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
                .0
                .entry(window_entity)
                .or_insert_with(|| CursorGrabLease {
                    original_visible: cursor.visible,
                    original_grab: cursor.grab_mode,
                    active_holders: EntityHashSet::default(),
                })
                .active_holders
                .insert(rig.entity);
        }
        if rig.pose.set_if_neq(next) {
            frame.writes.0.push(rig.entity);
        }
    }
    if resample {
        return;
    }
    frame.cursor_leases.0.retain(|&window, lease| {
        let Ok((_, _, mut cursor)) = frame.windows.get_mut(window) else {
            return false;
        };
        let active = !lease.active_holders.is_empty();
        let mut next = *cursor;
        next.visible = !active && lease.original_visible;
        next.grab_mode = if active {
            CursorGrabMode::Locked
        } else {
            lease.original_grab
        };
        cursor.set_if_neq(next);
        active
    });
}

const MAX_PITCH: f32 = FRAC_PI_2 - 0.001;

pub(super) fn clamp_pitch(pitch: f32, limit: f32) -> f32 {
    let limit = limit.clamp(0.0, MAX_PITCH);
    pitch.clamp(-limit, limit)
}

pub(super) fn view_rotation(yaw: f32, pitch: f32) -> Quat {
    Quat::from_rotation_y(yaw) * Quat::from_rotation_x(pitch)
}

pub(super) fn damping_weight(damping: f32, seconds: f32) -> f32 {
    if damping > 0.0 {
        -(-damping * seconds).exp_m1()
    } else {
        1.0
    }
}
