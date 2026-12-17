//! Orthographic tracking, framing, shake, and virtual shots.

mod settings;
mod tracking;
mod virtual_camera;

pub use settings::{CameraBounds2d, CameraFraming2d, CameraRig2d, CameraShake2d};
pub use tracking::{CameraShake2dState, CameraTarget2d, CameraTargetGroup2d, CameraTracking2d};
pub use virtual_camera::{CameraBrain2d, VirtualCamera2d};

use nara_animation::timeline::TimelineUpdateSet;
use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, VirtualTime,
};
use nara_core::Vec2;
use nara_ecs::{
    Component, IntoScheduleConfigs, On, Query, Res, ResMut, SystemParam,
    bevy_ecs::lifecycle::Remove,
};
use nara_render_2d::{
    CAMERA_2D_PLUGIN_ID, Camera2d,
    camera::{Camera2dExtractSet, CameraShot2d, CameraShotOverrides2d, CameraViews2d},
};
use nara_render_frame::view::CameraViewIdentity;
use nara_scene::spatial::{GlobalTransform2d, InheritedVisibility, SpatialSet};
use nara_window::PrimaryWindowId;

use crate::{
    blend::ShotIndex,
    exact_step,
    input::{CameraInput, CameraInputTarget, RoutedInput},
};
use tracking::CameraRigExtraction;
use virtual_camera::{VirtualCameras2d, queue_timeline_cuts};

pub const CAMERA_RIG_2D_PLUGIN_ID: PluginId = PluginId::new("nara.camera-rig-2d");

macro_rules! visit_schemas {
    ($visit:ident $(, $args:expr)*) => {
        $visit!(CameraBounds2d, CameraFraming2d, CameraRig2d, CameraShake2d, CameraBrain2d, VirtualCamera2d; $($args),*)
    };
}

pub(super) fn schemas()
-> Result<Vec<nara_reflect::ComponentSchema>, nara_reflect::ComponentCodecError> {
    visit_schemas!(collect_schemas)
}

/// Updates camera tracking and presentation effects. Attach [`CameraInputTarget`] to a
/// window camera and install the input plugin for middle-button pan and wheel zoom.
#[derive(Debug, Default, Clone, Copy)]
pub struct CameraRig2dPlugin;

impl Plugin for CameraRig2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(CAMERA_RIG_2D_PLUGIN_ID, PluginCategory::Render)
                .requires_plugins(&[CAMERA_2D_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        crate::input::install(app)?;
        tracking::register_rig_requirements(app)?;
        app.init_resource::<ShotIndex>()?;
        app.register_required_components::<CameraInputTarget, CameraControls2d>(
            CAMERA_RIG_2D_PLUGIN_ID,
        )?;
        app.add_observer(reset_removed_input)?;
        app.add_systems(
            CoreStage::Extract,
            (
                tracking::ensure_rig_state,
                queue_timeline_cuts::<false>,
                advance_frame_controls,
                prepare_overrides,
            )
                .chain()
                .in_set(Camera2dExtractSet::PrepareOverrides),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            (
                queue_timeline_cuts::<true>.after(TimelineUpdateSet::Commit),
                advance_fixed_controls.run_if(exact_step),
            )
                .in_set(FixedUpdateSet::Finalize)
                .after(SpatialSet::AfterFixed),
        )?;
        self.finish(app)
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        visit_schemas!(register_schemas, app, CAMERA_RIG_2D_PLUGIN_ID)
    }
}

#[derive(Default, Component)]
#[component(clone_behavior = Ignore)]
struct CameraControls2d {
    input: RoutedInput,
    pan: Vec2,
    log_zoom: f32,
}

fn reset_removed_input(
    event: On<Remove<CameraInputTarget>>,
    mut controls: Query<&mut CameraControls2d>,
) {
    if let Ok(mut state) = controls.get_mut(event.entity) {
        *state = CameraControls2d::default();
    }
}

type ControlCameras<'w, 's> = Query<
    'w,
    's,
    (
        &'static Camera2d,
        &'static CameraViewIdentity<Camera2d>,
        Option<&'static InheritedVisibility>,
        &'static CameraInputTarget,
        &'static mut CameraControls2d,
    ),
>;

#[derive(SystemParam)]
struct ControlFrame<'w, 's> {
    input: CameraInput<'w, 's>,
    primary: Option<Res<'w, PrimaryWindowId>>,
    cameras: ControlCameras<'w, 's>,
}

fn advance_frame_controls(frame: ControlFrame, time: Res<VirtualTime>) {
    advance_controls(frame, time.delta);
}

fn advance_fixed_controls(frame: ControlFrame, time: Res<FixedTime>) {
    advance_controls(frame, time.delta());
}

fn advance_controls(mut frame: ControlFrame, delta: std::time::Duration) {
    let primary = frame.primary.as_ref().map(|primary| primary.0);
    for (camera, identity, visibility, &target, mut state) in &mut frame.cameras {
        let active = camera.enabled && visibility.is_none_or(|visibility| visibility.get());
        let window = camera.target.window_id(primary);
        let route = (active && Some(target.window_id()) == window).then_some(target);
        let controls = state.input.sample(&frame.input, route);
        if delta.is_zero() || route.is_none() {
            continue;
        }
        if controls.pan != Vec2::ZERO
            && let Some(view) = identity.id()
            && let Some(motion) =
                frame
                    .input
                    .views
                    .world_delta_2d(target.window_id(), view, controls.pan)
        {
            state.pan -= motion;
        }
        state.log_zoom = (state.log_zoom + 0.12 * controls.wheel).clamp(-4.0, 4.0);
    }
}

type Cameras<'w, 's> = Query<
    'w,
    's,
    (
        &'static Camera2d,
        &'static GlobalTransform2d,
        Option<&'static mut CameraBrain2d>,
        Option<(&'static CameraInputTarget, &'static CameraControls2d)>,
    ),
>;

fn prepare_overrides(
    views: Res<CameraViews2d>,
    mut overrides: ResMut<CameraShotOverrides2d>,
    time: Res<VirtualTime>,
    mut rigs: CameraRigExtraction,
    shots: VirtualCameras2d,
    mut cameras: Cameras,
    index: Res<ShotIndex>,
) {
    rigs.advance_shakes(&time);
    for view in views.iter() {
        let entity = view.camera_entity;
        let Ok((camera, global, brain, controls)) = cameras.get_mut(entity) else {
            continue;
        };
        let authored = CameraShot2d::new(global.affine(), camera);
        let Some(fallback) = rigs.track(entity, view.id, authored, view.viewport, &time) else {
            continue;
        };
        let mut shot = brain.map_or(fallback, |mut brain| {
            brain.advance(&shots, &index, fallback, time.delta.as_secs_f64())
        });
        if let Some((_, state)) = controls {
            shot.pose.translation += state.pan;
            shot.zoom *= state.log_zoom.exp();
        }
        if let Some(mapping) = shot.half_view(view.viewport).and_then(|half_view| {
            let pose = rigs.display_pose(entity, shot.pose, half_view, rigs.shake(entity));
            CameraShot2d { pose, ..shot }
                .mapping(view.viewport)
                .or_else(|| shot.mapping(view.viewport))
        }) {
            overrides.insert(entity, mapping);
        }
    }
}
