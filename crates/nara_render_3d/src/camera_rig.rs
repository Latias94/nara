//! Frame-driven rigs for root [`Camera3d`] entities.

mod fly;
mod input;
mod orbit;
mod spring_arm;

pub use fly::{FlyCamera3d, FlyCameraCommand3d};
pub use orbit::OrbitCamera3d;
pub use spring_arm::SpringArmCamera3d;
#[cfg(feature = "physics")]
pub use spring_arm::SpringArmCollision3d;

use std::f32::consts::FRAC_PI_2;

use nara_app::{
    App, CoreStage, FixedUpdateSet, FrameExecutionStart, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, RealTime, VirtualTime,
};
use nara_core::{Quat, Vec3};
use nara_ecs::{
    ChildOf, DetectChangesMut, Entity, Has, IntoScheduleConfigs, Or, Query, Res, SystemParam, With,
    bevy_ecs::{self, query::QueryData, schedule::common_conditions::any_match_filter},
};
use nara_input::{INPUT_PLUGIN_ID, InputFrame, InputWindowId};
use nara_scene::spatial::{
    GlobalTransform3d, InheritedVisibility, Transform3d, propagate_spatial_3d,
};
use nara_window::{CursorGrabMode, CursorOptions, PrimaryWindowId, Window, WindowId};

use crate::{Camera3d, RENDER_3D_PLUGIN_ID};

/// Installs the stock camera controller systems. Add a single rig alongside [`Camera3d`] on
/// a scene root. Follow targets may be anywhere in the 3D scene hierarchy.
///
/// Enabled, visible root cameras advance once per elapsed frame before view extraction, or once
/// after an exact fixed step. Wheel zoom requires a known logical pointer position.
/// Follow targets should be written before the corresponding scene spatial propagation.
/// Stock fly and orbit controls see only the selected seat's unconsumed input in the target window.
/// Image targets never read stock controls. Disable stock input on inactive rigs that share a
/// window and seat.
#[derive(Clone, Copy, Debug, Default)]
pub struct CameraRig3dPlugin;

/// Stable ID for the stock 3D camera controller plugin.
pub const CAMERA_RIG_3D_PLUGIN_ID: PluginId = PluginId::new("nara.render.3d.camera-rig");

impl Plugin for CameraRig3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(CAMERA_RIG_3D_PLUGIN_ID, PluginCategory::Render)
                .requires_plugins(&[INPUT_PLUGIN_ID, RENDER_3D_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.add_systems(
            CoreStage::Extract,
            advance_rigs.before(propagate_spatial_3d),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            (advance_rigs, propagate_spatial_3d)
                .chain()
                .after(FixedUpdateSet::Finalize)
                .run_if(exact_step)
                .run_if(any_match_filter::<HasRig>),
        )?;
        Ok(())
    }
}

fn exact_step(now: Res<RealTime>, start: Option<Res<FrameExecutionStart>>) -> bool {
    start.is_none_or(|start| start.frame() != now.frame)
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
    orbit: Option<&'static mut OrbitCamera3d>,
    spring: Option<&'static mut SpringArmCamera3d>,
}

type HasRig = Or<(
    With<FlyCamera3d>,
    With<OrbitCamera3d>,
    With<SpringArmCamera3d>,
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
        let mut next = *rig.pose;
        match (rig.fly, rig.orbit, rig.spring) {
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
            (None, Some(mut orbit), None) if active => {
                let controls = orbit.controls(window, &frame.input);
                let wants_grab = seconds > 0.0 && orbit.wants_cursor_grab();
                let next_saved = sync_rig_cursor_grab(
                    &mut frame.windows,
                    window_id,
                    wants_grab,
                    orbit.saved_cursor(),
                );
                orbit.set_saved_cursor(next_saved);
                if let Some(origin) = orbit.target.map_or(Some(Vec3::ZERO), target_position) {
                    let controls = if seconds > 0.0 {
                        controls
                    } else {
                        Default::default()
                    };
                    orbit.advance(&mut next, origin, controls, seconds);
                }
            }
            (None, None, Some(mut spring)) if active => {
                if let Some(target) = target_position(spring.target) {
                    spring.advance(
                        &mut next,
                        target,
                        seconds,
                        #[cfg(feature = "physics")]
                        &mut frame.physics,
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
                if let Some(mut orbit) = orbit {
                    orbit.controls(None, &frame.input);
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
mod tests;
