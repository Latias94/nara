//! Frame-driven rigs for root [`Camera3d`] entities.

mod fly;
mod input;
mod orbit;
mod shake;
mod spring_arm;
mod virtual_camera;

pub use fly::{FlyCamera3d, FlyCameraCommand3d};
pub use nara_render_data::{CameraShake3d, OrbitCamera3d, SpringArm3d, SpringArmSweep3d};
pub use orbit::OrbitCameraState3d;
pub use shake::CameraShake3dState;
#[cfg(feature = "physics")]
pub use spring_arm::SpringArmCollision3d;
pub use spring_arm::SpringArmState3d;
use virtual_camera::{CameraBlendTiming3d, advance_brains, discard_brain_timing, rebase_brain};
pub use virtual_camera::{CameraBrain3d, VirtualCamera3d};

use std::f32::consts::FRAC_PI_2;

use nara_app::{
    App, CoreStage, FixedUpdateSet, FrameExecutionStart, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, RealTime, VirtualTime,
};
use nara_core::{Quat, Vec3};
use nara_ecs::{
    ChildOf, Commands, Component, DetectChangesMut, Entity, Has, IntoScheduleConfigs, Or, Query,
    Res, ResMut, SystemParam, With, Without, World,
    bevy_ecs::{self, query::QueryData, schedule::common_conditions::any_match_filter},
};
use nara_input::{INPUT_PLUGIN_ID, InputFrame, InputWindowId};
use nara_scene::spatial::{
    GlobalTransform3d, InheritedVisibility, Transform3d, propagate_spatial_3d,
};
use nara_scene::{
    SceneManager, SceneMember, WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebaseSet,
};
use nara_window::{CursorGrabMode, CursorOptions, PrimaryWindowId, Window, WindowId};

use nara_render_core::scene3d::{
    Camera3d, Camera3dExtractSet, CameraShotOverride3d, CameraShotOverrides3d,
};

use crate::rebase::rebase_query;

/// Installs the stock camera controller systems. Add a single rig alongside [`Camera3d`] on
/// a scene root. Follow targets may be anywhere in the 3D scene hierarchy.
///
/// Enabled, visible root cameras advance once per elapsed frame before view extraction, or once
/// after an exact fixed step. Wheel zoom requires a known logical pointer position.
/// Follow targets should be written before the corresponding scene spatial propagation.
/// Stock fly and orbit controls see only the selected seat's unconsumed input in the target window.
/// Image targets never read stock controls. Disable stock input on inactive rigs that share a
/// window and seat. A [`CameraBrain3d`] can blend virtual shots over the rig's pose, and
/// [`CameraShake3d`] offsets the final extracted view in camera-local space.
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
        nara_render_core::scene3d::install_camera3d_extraction(app)?;
        app.register_required_components::<CameraBrain3d, Camera3d>(CAMERA_RIG_3D_PLUGIN_ID)?;
        app.register_required_components::<CameraBrain3d, CameraBlendTiming3d>(
            CAMERA_RIG_3D_PLUGIN_ID,
        )?;
        app.add_observer(discard_brain_timing)?;
        app.register_required_components::<OrbitCamera3d, OrbitCameraState3d>(
            CAMERA_RIG_3D_PLUGIN_ID,
        )?;
        app.register_required_components::<SpringArm3d, SpringArmState3d>(CAMERA_RIG_3D_PLUGIN_ID)?;
        shake::install(app)?;
        app.add_systems(WorldOriginRebase, rebase_rigs.in_set(WorldOriginRebaseSet))?
            .add_systems(
                CoreStage::Extract,
                (advance_brains, prepare_overrides)
                    .chain()
                    .in_set(Camera3dExtractSet::PrepareOverrides),
            )?;
        app.add_systems(
            CoreStage::Extract,
            (
                maintain_rig_state,
                shake::maintain_shake_state,
                advance_rigs,
            )
                .chain()
                .before(propagate_spatial_3d),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            (maintain_rig_state, advance_rigs, propagate_spatial_3d)
                .chain()
                .after(FixedUpdateSet::Finalize)
                .run_if(exact_step)
                .run_if(any_match_filter::<HasRig>),
        )?;
        Ok(())
    }
}

fn rebase_rigs(world: &mut World) {
    let delta = world.resource::<WorldOriginRebaseEvent>().delta;
    for mut spring in rebase_query::<&mut SpringArmState3d, ()>(world).iter_mut(world) {
        spring.rebase(delta);
    }
    let mut orbits = rebase_query::<
        (&mut OrbitCamera3d, Option<&mut OrbitCameraState3d>),
        Without<CameraTarget3d>,
    >(world);
    for (mut settings, state) in orbits.iter_mut(world) {
        if settings.target.is_none() {
            settings.focus -= delta;
            if let Some(mut state) = state {
                state.rebase(delta);
            }
        }
    }
    let mut brains = rebase_query::<(&mut CameraBrain3d, &mut CameraBlendTiming3d), ()>(world);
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
        let fallback = virtual_camera::CameraShot3d::new(global.affine(), camera.projection);
        let shot = effects
            .brains
            .get(entity)
            .ok()
            .and_then(CameraBrain3d::current_shot);
        let offset = effects
            .shakes
            .get_mut(entity)
            .ok()
            .and_then(|(settings, mut state)| state.advance(settings, &effects.time));
        if shot.is_some() || offset.is_some() {
            let shot = shot.unwrap_or(fallback);
            overrides.insert(
                entity,
                CameraShotOverride3d {
                    world_from_camera: shot.pose.into(),
                    projection: shot.projection,
                    local_offset: offset,
                },
            );
        }
    }
}

fn exact_step(now: Res<RealTime>, start: Option<Res<FrameExecutionStart>>) -> bool {
    start.is_none_or(|start| start.frame() != now.frame)
}

/// A live target for a code-first orbit camera or spring arm.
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
    scene: Option<&'static SceneMember>,
    #[cfg(feature = "physics")]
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
    time: Res<'w, VirtualTime>,
    input: Res<'w, InputFrame>,
    primary: Option<Res<'w, PrimaryWindowId>>,
    windows: Query<'w, 's, (&'static Window, &'static mut CursorOptions)>,
    #[cfg(feature = "physics")]
    physics: spring_arm::SpringArmPhysics<'w, 's>,
    world_poses: Query<'w, 's, &'static GlobalTransform3d>,
    cameras: Query<'w, 's, RigCamera, HasRig>,
    scenes: Option<Res<'w, SceneManager>>,
    commands: Commands<'w, 's>,
}

fn sync_rig_cursor_grab(
    windows: &mut Query<'_, '_, (&'static Window, &'static mut CursorOptions)>,
    target_window: Option<WindowId>,
    wants_grab: bool,
    saved: Option<(WindowId, bool, CursorGrabMode)>,
) -> Option<(WindowId, bool, CursorGrabMode)> {
    match (wants_grab.then_some(target_window).flatten(), saved) {
        (Some(window_id), Some((saved_id, prev_visible, prev_grab))) if saved_id == window_id => {
            if let Some((_, mut cursor)) = windows.iter_mut().find(|(w, _)| w.id == window_id) {
                cursor.visible = false;
                cursor.grab_mode = CursorGrabMode::Locked;
            }
            Some((saved_id, prev_visible, prev_grab))
        }
        (Some(window_id), previous) => {
            if let Some((old_id, prev_visible, prev_grab)) = previous
                && let Some((_, mut cursor)) = windows.iter_mut().find(|(w, _)| w.id == old_id)
            {
                cursor.visible = prev_visible;
                cursor.grab_mode = prev_grab;
            }
            if let Some((_, mut cursor)) = windows.iter_mut().find(|(w, _)| w.id == window_id) {
                let record = (window_id, cursor.visible, cursor.grab_mode);
                cursor.visible = false;
                cursor.grab_mode = CursorGrabMode::Locked;
                Some(record)
            } else {
                None
            }
        }
        (None, Some((old_id, prev_visible, prev_grab))) => {
            if let Some((_, mut cursor)) = windows.iter_mut().find(|(w, _)| w.id == old_id) {
                cursor.visible = prev_visible;
                cursor.grab_mode = prev_grab;
            }
            None
        }
        (None, None) => None,
    }
}

fn advance_rigs(mut frame: RigFrame) {
    let primary = frame.primary.as_ref().map(|primary| primary.0);
    let seconds = frame.time.delta_seconds();
    for mut rig in &mut frame.cameras {
        let active = !rig.child
            && rig.camera.is_some_and(|camera| camera.enabled)
            && rig.visibility.is_some_and(|visibility| visibility.get());
        let window_id = rig
            .camera
            .and_then(|camera| camera.target.window_id(primary));
        let window = window_id.map(|window| InputWindowId::new(window.get()));
        let target_position = |target| {
            (target != rig.entity)
                .then(|| frame.world_poses.get(target).ok())
                .flatten()
                .map(GlobalTransform3d::translation)
        };
        let resolve_target = |target| {
            rig.target.map(|target| target.0).or_else(|| {
                frame
                    .scenes
                    .as_deref()?
                    .entities(rig.scene?.0)?
                    .get(&target?)
                    .copied()
            })
        };
        let mut next = *rig.pose;
        if rig.orbit.is_none()
            && let Some(state) = rig.orbit_state.as_deref()
        {
            sync_rig_cursor_grab(&mut frame.windows, None, false, state.saved_cursor());
            frame
                .commands
                .entity(rig.entity)
                .try_remove::<OrbitCameraState3d>();
        }
        match (rig.fly, rig.orbit.zip(rig.orbit_state), rig.spring) {
            (Some(mut fly), None, None) if active => {
                let (command, wheel) = fly.sample_controls(window, &frame.input);
                let wants_grab = seconds > 0.0 && fly.wants_cursor_grab();
                let next_saved = sync_rig_cursor_grab(
                    &mut frame.windows,
                    window_id,
                    wants_grab,
                    fly.saved_cursor(),
                );
                fly.set_saved_cursor(next_saved);
                if seconds > 0.0 {
                    fly.advance(&mut next, command, wheel, seconds);
                }
            }
            (None, Some((settings, mut orbit)), None) if active => {
                let controls = orbit.controls(window, &frame.input, settings.input_seat);
                let wants_grab =
                    seconds > 0.0 && settings.grab_cursor_on_drag && orbit.wants_cursor_grab();
                let next_saved = sync_rig_cursor_grab(
                    &mut frame.windows,
                    window_id,
                    wants_grab,
                    orbit.saved_cursor(),
                );
                orbit.set_saved_cursor(next_saved);
                let origin = if settings.target.is_none() && rig.target.is_none() {
                    Some(Vec3::ZERO)
                } else {
                    resolve_target(settings.target).and_then(target_position)
                };
                if let Some(origin) = origin {
                    let controls = if seconds > 0.0 {
                        controls
                    } else {
                        Default::default()
                    };
                    orbit.advance(settings, &mut next, origin, controls, seconds);
                }
            }
            (None, None, Some((settings, mut spring))) if active => {
                if let Some(target) = resolve_target(settings.target)
                    && let Some(position) = target_position(target)
                {
                    spring.advance(
                        settings,
                        &mut next,
                        (target, position),
                        seconds,
                        #[cfg(feature = "physics")]
                        &mut frame.physics,
                        #[cfg(feature = "physics")]
                        rig.collision.copied().unwrap_or_default(),
                    );
                }
            }
            (fly, orbit, _) => {
                if let Some(mut fly) = fly {
                    let _ = fly.sample_controls(None, &frame.input);
                    fly.reset_motion();
                    let next_saved =
                        sync_rig_cursor_grab(&mut frame.windows, None, false, fly.saved_cursor());
                    fly.set_saved_cursor(next_saved);
                }
                if let Some((_, mut orbit)) = orbit {
                    orbit.controls(None, &frame.input, None);
                    let next_saved =
                        sync_rig_cursor_grab(&mut frame.windows, None, false, orbit.saved_cursor());
                    orbit.set_saved_cursor(next_saved);
                }
            }
        }
        rig.pose.set_if_neq(next);
    }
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
#[path = "../tests/unit/camera_rig/tests.rs"]
mod tests;
