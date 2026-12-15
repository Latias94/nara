//! Camera controllers for root [`Camera3d`] entities.

mod fly;
mod lens;
mod orbit;
mod settings;
mod shake;
mod shots;
mod spring_arm;
mod virtual_camera;

pub use fly::{FlyCamera3d, FlyCameraCommand3d};
pub use lens::{CameraLens3d, LensTrack3d, LensTracks, sync_lens_to_camera};
use lens::{sync_lens_dof, sync_lens_projection};
pub use orbit::OrbitCameraState3d;
pub use settings::{CameraShake3d, OrbitCamera3d, SpringArm3d, SpringArmSweep3d};
pub use shake::CameraShake3dState;
pub use shots::{CameraBrain3d, CameraShot3d, VirtualCamera3d};
use spring_arm::ArmGoal;
#[cfg(feature = "physics-3d")]
pub use spring_arm::SpringArmCollision3d;
pub use spring_arm::SpringArmState3d;
use virtual_camera::{
    CameraBlendTiming3d, advance_camera_frame, discard_brain_timing, publish_brain_poses,
    queue_fixed_timeline_cuts, rebase_brain, rebase_brain_poses, resample_active_brains,
    restore_brain_poses,
};

use std::{collections::HashMap, f32::consts::FRAC_PI_2};

use nara_animation::{PoseEntity3d, PosePostProcessSet, timeline::TimelineUpdateSet};
use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, RealTime, VirtualTime,
};
use nara_core::{Quat, Vec3};
use nara_ecs::{
    ChildOf, Commands, Component, DetectChangesMut, Entity, Has, IntoScheduleConfigs, Or, Query,
    Res, ResMut, Resource, SystemParam, With, Without, World,
    bevy_ecs::{self, entity::EntityHashSet, query::QueryData},
    query_including_disabled,
};
use nara_input::INPUT_PLUGIN_ID;
use nara_scene::spatial::{
    GlobalTransform3d, InheritedVisibility, Spatial3dPass, SpatialPropagation3d, SpatialSet,
    Transform3d, propagate_spatial_3d,
};
use nara_scene::{
    SceneManager, SceneMember, WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebaseSet,
};
use nara_window::{CursorGrabMode, CursorOptions, PrimaryWindowId, Window};

use crate::{
    exact_step,
    input::{CameraInput, CameraInputTarget},
};

use nara_render_3d::camera::{
    Camera3d, Camera3dExtractSet, CameraShotOverride3d, CameraShotOverrides3d,
};

/// Installs the stock camera controller systems. Add a rig alongside [`Camera3d`] on a scene
/// root. Combine [`OrbitCamera3d`] with [`SpringArm3d`] to damp and sweep the orbit's desired
/// view. In this configuration the orbit owns angles and distance, the arm adds its pivot
/// offset and collision response, and the orbit's authored target takes precedence.
///
/// Enabled, visible rigs advance once per elapsed frame or exact fixed step. Wheel zoom requires
/// a known logical pointer position.
/// Follow targets should be written before the corresponding scene spatial propagation.
/// Stock fly and orbit controls see only the selected seat's unconsumed input in the target window.
/// Use [`CameraInputTarget::viewport`] when rigs share a window and seat.
/// [`CameraBrain3d`] drives the physical camera and its descendants from virtual shots. The rig
/// supplies its fallback pose. [`CameraShake3d`] offsets the extracted view.
#[derive(Clone, Copy, Debug, Default)]
pub struct CameraRig3dPlugin;

/// Stable ID for the stock 3D camera controller plugin.
pub const CAMERA_RIG_3D_PLUGIN_ID: PluginId = PluginId::new("nara.render.3d.camera-rig");

impl Plugin for CameraRig3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(CAMERA_RIG_3D_PLUGIN_ID, PluginCategory::Render)
                .requires_plugins(&[INPUT_PLUGIN_ID, nara_scene::spatial::SPATIAL_3D_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        crate::input::install(app)?;
        nara_render_3d::camera::install_camera3d_extraction(app)?;
        app.register_required_components::<CameraBrain3d, Camera3d>(CAMERA_RIG_3D_PLUGIN_ID)?;
        app.register_required_components::<CameraBrain3d, CameraBlendTiming3d>(
            CAMERA_RIG_3D_PLUGIN_ID,
        )?;
        app.add_observer(discard_brain_timing)?;
        app.register_required_components::<OrbitCamera3d, OrbitCameraState3d>(
            CAMERA_RIG_3D_PLUGIN_ID,
        )?;
        app.register_required_components::<SpringArm3d, SpringArmState3d>(CAMERA_RIG_3D_PLUGIN_ID)?;
        app.init_resource::<CursorGrabLeases>()?;
        app.init_resource::<PreparedCameraFrame>()?;
        shake::install(app)?;
        app.add_systems(
            WorldOriginRebase,
            (rebase_rigs, rebase_brain_poses)
                .chain()
                .in_set(WorldOriginRebaseSet),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            (
                restore_brain_poses.before(Spatial3dPass(SpatialSet::PostUpdate)),
                (maintain_rig_state, advance_frame_rigs, propagate_rig_poses)
                    .chain()
                    .run_if(has_rigs_or_leases)
                    .after(Spatial3dPass(SpatialSet::PostUpdate))
                    .before(PosePostProcessSet::Prepare)
                    .before(WorldOriginRebaseSet),
                (
                    advance_camera_frame,
                    (publish_brain_poses, propagate_directed_poses)
                        .chain()
                        .run_if(has_brains),
                    mark_camera_frame_prepared,
                )
                    .chain()
                    .after(Spatial3dPass(SpatialSet::PostUpdate))
                    .after(propagate_rig_poses)
                    .after(PosePostProcessSet::SyncSockets)
                    .before(WorldOriginRebaseSet),
            )
                .in_set(SpatialSet::PostUpdate),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            (
                restore_brain_poses.before(Spatial3dPass(SpatialSet::AfterFixed)),
                (
                    (maintain_rig_state, advance_fixed_rigs, propagate_rig_poses)
                        .chain()
                        .run_if(exact_step)
                        .run_if(has_rigs_or_leases),
                    (
                        sync_lens_projection,
                        queue_fixed_timeline_cuts.after(TimelineUpdateSet::Commit),
                        resample_active_brains,
                        publish_brain_poses,
                        propagate_directed_poses,
                    )
                        .chain()
                        .run_if(has_brains),
                )
                    .chain()
                    .after(Spatial3dPass(SpatialSet::AfterFixed))
                    .before(WorldOriginRebaseSet),
            )
                .in_set(SpatialSet::AfterFixed)
                .in_set(FixedUpdateSet::Finalize),
        )?
        .add_systems(
            CoreStage::Extract,
            (restore_brain_poses, maintain_rig_state, advance_frame_rigs)
                .chain()
                .before(propagate_spatial_3d)
                .run_if(camera_frame_unprepared),
        )?
        .add_systems(
            CoreStage::Extract,
            (
                (
                    advance_camera_frame,
                    (publish_brain_poses, propagate_directed_poses)
                        .chain()
                        .run_if(has_brains),
                )
                    .chain()
                    .run_if(camera_frame_unprepared),
                shake::maintain_shake_state,
                sync_lens_dof,
                prepare_overrides,
            )
                .chain()
                .in_set(Camera3dExtractSet::PrepareOverrides),
        )?;
        self.finish(app)
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        visit_schemas!(register_schemas, app, CAMERA_RIG_3D_PLUGIN_ID)
    }
}

macro_rules! visit_schemas {
    ($visit:ident $(, $args:expr)*) => {
        $visit!(FlyCamera3d, OrbitCamera3d, SpringArm3d, CameraShake3d, CameraBrain3d, VirtualCamera3d, CameraLens3d; $($args),*)
    };
}
use visit_schemas;

pub(super) fn schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    visit_schemas!(collect_schemas)
}

#[derive(Default, Resource)]
struct PreparedCameraFrame(Option<u64>);

fn mark_camera_frame_prepared(now: Res<RealTime>, mut frame: ResMut<PreparedCameraFrame>) {
    frame.0 = Some(now.frame);
}

fn camera_frame_unprepared(now: Res<RealTime>, frame: Res<PreparedCameraFrame>) -> bool {
    frame.0 != Some(now.frame)
}

fn has_brains(brains: Query<(), With<CameraBrain3d>>) -> bool {
    !brains.is_empty()
}

fn propagate_rig_poses(spatial: SpatialPropagation3d) {
    propagate_spatial_3d(spatial);
}

fn propagate_directed_poses(spatial: SpatialPropagation3d) {
    propagate_spatial_3d(spatial);
}

fn rebase_rigs(world: &mut World) {
    let delta = world.resource::<WorldOriginRebaseEvent>().delta;
    for mut spring in query_including_disabled::<&mut SpringArmState3d, ()>(world).iter_mut(world) {
        spring.rebase(delta);
    }
    let mut orbits = query_including_disabled::<
        (
            &mut OrbitCamera3d,
            Option<&mut OrbitCameraState3d>,
            Option<&SpringArm3d>,
        ),
        Without<CameraTarget3d>,
    >(world);
    for (mut settings, state, arm) in orbits.iter_mut(world) {
        if settings.target.is_none() && arm.is_none_or(|arm| arm.target.is_none()) {
            settings.focus -= delta;
            if let Some(mut state) = state {
                state.rebase(delta);
            }
        }
    }
    let mut brains =
        query_including_disabled::<(&mut CameraBrain3d, &mut CameraBlendTiming3d), ()>(world);
    for (mut brain, mut timing) in brains.iter_mut(world) {
        rebase_brain(&mut brain, &mut timing, delta);
    }
}

/// The brain supplies the unshaken presentation pose. Shake is sampled once for the view.
#[derive(SystemParam)]
struct CameraEffects3d<'w, 's> {
    time: Res<'w, VirtualTime>,
    brains: Query<'w, 's, &'static CameraBrain3d>,
    shakes: Query<'w, 's, (&'static CameraShake3d, &'static mut CameraShake3dState)>,
}

fn prepare_overrides(
    mut effects: CameraEffects3d,
    cameras: Query<(Entity, &Camera3d, &GlobalTransform3d)>,
    mut overrides: ResMut<CameraShotOverrides3d>,
) {
    for (entity, camera, global) in &cameras {
        let projection = effects
            .brains
            .get(entity)
            .ok()
            .and_then(CameraBrain3d::current_shot)
            .map(|shot| shot.projection);
        let offset = effects
            .shakes
            .get_mut(entity)
            .ok()
            .and_then(|(settings, mut state)| state.advance(settings, &effects.time));
        if projection.is_some() || offset.is_some() {
            overrides.insert(
                entity,
                CameraShotOverride3d {
                    world_from_camera: global.matrix(),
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

/// Overrides the configured target of the orbit camera or spring arm on this entity.
#[derive(Debug, Clone, Copy, Component)]
pub struct CameraTarget3d(pub Entity);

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
    camera: Option<&'static Camera3d>,
    visibility: Option<&'static InheritedVisibility>,
    child: Has<ChildOf>,
    pose: &'static mut Transform3d,
    fly: Option<&'static mut FlyCamera3d>,
    orbit: Option<&'static OrbitCamera3d>,
    orbit_state: Option<&'static mut OrbitCameraState3d>,
    spring: Option<(&'static SpringArm3d, &'static mut SpringArmState3d)>,
    target: Option<&'static CameraTarget3d>,
    input_target: Option<&'static CameraInputTarget>,
    scene: Option<&'static SceneMember>,
    #[cfg(feature = "physics-3d")]
    collision: Option<&'static SpringArmCollision3d>,
}

type HasRig = Or<(
    With<FlyCamera3d>,
    With<OrbitCamera3d>,
    With<SpringArm3d>,
    With<OrbitCameraState3d>,
    With<SpringArmState3d>,
)>;

#[derive(SystemParam)]
struct RigFrame<'w, 's> {
    input: CameraInput<'w, 's>,
    primary: Option<Res<'w, PrimaryWindowId>>,
    windows: Query<'w, 's, (Entity, &'static Window, &'static mut CursorOptions)>,
    cursor_leases: ResMut<'w, CursorGrabLeases>,
    #[cfg(feature = "physics-3d")]
    physics: spring_arm::SpringArmPhysics<'w, 's>,
    world_poses: Query<'w, 's, &'static GlobalTransform3d>,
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

fn advance_frame_rigs(frame: RigFrame, time: Res<VirtualTime>) {
    advance_rigs(frame, time.delta_seconds());
}

fn advance_fixed_rigs(frame: RigFrame, time: Res<FixedTime>) {
    advance_rigs(frame, time.delta().as_secs_f32());
}

fn advance_rigs(mut frame: RigFrame, seconds: f32) {
    let primary = frame.primary.as_ref().map(|primary| primary.0);
    for lease in frame.cursor_leases.0.values_mut() {
        lease.active_holders.clear();
    }
    for mut rig in &mut frame.cameras {
        let active = !rig.child
            && rig.camera.is_some_and(|camera| camera.enabled)
            && rig.visibility.is_some_and(|visibility| visibility.get());
        let window_id = rig
            .camera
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
                .map(GlobalTransform3d::translation)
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
        let wants_grab = match (rig.fly, rig.orbit.zip(rig.orbit_state), rig.spring) {
            (Some(mut fly), None, None) if active => {
                let target = input_target(fly.input_seat);
                let (command, wheel) = fly.sample_controls(&frame.input, target);
                if seconds > 0.0 {
                    fly.advance(&mut next, command, wheel, seconds);
                }
                fly.wants_cursor_grab()
            }
            (None, Some((settings, mut orbit)), spring) if active => {
                let controls = orbit.controls(&frame.input, input_target(settings.input_seat));
                let authored_target = settings.target.or_else(|| spring.as_ref()?.0.target);
                let target = if authored_target.is_none() && rig.target.is_none() {
                    Some((rig.entity, Vec3::ZERO))
                } else {
                    resolve_target(authored_target)
                        .and_then(|target| Some((target, target_position(target)?)))
                };
                if let Some((target, origin)) = target {
                    let controls = if seconds > 0.0 {
                        controls
                    } else {
                        Default::default()
                    };
                    if let Some(shot) = orbit.advance(settings, origin, controls, seconds) {
                        if let Some((settings, mut spring)) = spring {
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
            (None, None, Some((settings, mut spring))) if active => {
                if let Some(target) = resolve_target(settings.target)
                    && let Some(position) = target_position(target)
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
        };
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
        rig.pose.set_if_neq(next);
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

fn clamp_pitch(pitch: f32, limit: f32) -> f32 {
    let limit = limit.clamp(0.0, MAX_PITCH);
    pitch.clamp(-limit, limit)
}

fn view_rotation(yaw: f32, pitch: f32) -> Quat {
    Quat::from_rotation_y(yaw) * Quat::from_rotation_x(pitch)
}

fn damping_weight(damping: f32, seconds: f32) -> f32 {
    if damping > 0.0 {
        -(-damping * seconds).exp_m1()
    } else {
        1.0
    }
}

#[cfg(test)]
#[path = "../tests/unit/rig3d/tests.rs"]
mod tests;
