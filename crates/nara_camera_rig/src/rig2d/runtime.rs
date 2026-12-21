use super::{
    CameraBounds2d, CameraBrain2d, CameraFraming2d, CameraRig2d, CameraShake2d, VirtualCamera2d,
    tracking::{self, CameraRigExtraction},
    virtual_camera::{VirtualCameras2d, capture_fixed_timeline_cuts, index_shots, rebase_brains},
};
use nara_app::{
    App, CoreStage, FixedTime, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
    RealTime, VirtualTime,
};
use nara_core::Vec2;
use nara_ecs::{
    Component, IntoScheduleConfigs, Local, On, Query, Res, ResMut, Resource, SystemParam,
    bevy_ecs::lifecycle::Remove,
};
use nara_render_2d::{
    CAMERA_2D_PLUGIN_ID, Camera2d,
    camera::{Camera2dExtractSet, CameraShot2d, CameraShotOverrides2d, CameraViews2d},
};
use nara_render_frame::view::CameraViewIdentity;
use nara_scene::{
    WorldOriginRebase,
    spatial::{
        GlobalTransform, InheritedVisibility, OriginRebaseHandlerSet, SpatialExtractSet,
        SpatialFixedSet, SpatialRoots, SpatialSet,
    },
};
use nara_window::PrimaryWindowId;

use crate::{
    blend::ShotIndex,
    effects::CameraCutReader,
    exact_step,
    input::{CameraInput, CameraInputTarget, RoutedInput},
};

pub const CAMERA_RIG_2D_PLUGIN_ID: PluginId = PluginId::new("nara.camera-rig-2d");

/// Updates camera tracking and presentation effects. Attach [`CameraInputTarget`] to a
/// window camera and install the input plugin for middle-button pan and wheel zoom.
#[derive(Debug, Default, Clone, Copy)]
pub struct CameraRig2dPlugin;

impl Plugin for CameraRig2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(CAMERA_RIG_2D_PLUGIN_ID, PluginCategory::Render)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[CAMERA_2D_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        crate::input::install(app)?;
        tracking::register_rig_requirements(app)?;
        app.init_resource::<ShotIndex>()?;
        app.init_resource::<PreparedControls>()?;
        app.register_required_components::<CameraInputTarget, CameraControls2d>(
            CAMERA_RIG_2D_PLUGIN_ID,
        )?;
        app.add_observer(reset_removed_input)?;
        app.add_systems(
            WorldOriginRebase,
            (tracking::rebase_tracking, rebase_brains)
                .chain()
                .in_set(OriginRebaseHandlerSet::Cameras)
                .before(crate::CameraRig3dSet),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            (tracking::ensure_rig_state, advance_frame_controls)
                .chain()
                .in_set(SpatialSet::CameraRig)
                .before(crate::CameraRig3dSet),
        )?
        .add_systems(
            CoreStage::Extract,
            (tracking::ensure_rig_state, advance_frame_controls)
                .chain()
                .in_set(SpatialExtractSet::PrepareCamera)
                .before(crate::CameraRig3dSet),
        )?
        .add_systems(
            CoreStage::Extract,
            prepare_overrides.in_set(Camera2dExtractSet::PrepareOverrides),
        )?
        .add_systems(
            CoreStage::FixedUpdate,
            (
                capture_fixed_timeline_cuts,
                advance_fixed_controls.run_if(exact_step),
            )
                .chain()
                .in_set(SpatialFixedSet::Camera2d),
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

#[derive(Default, Resource)]
struct PreparedControls(Option<u64>);

fn advance_frame_controls(
    frame: ControlFrame,
    now: Res<RealTime>,
    time: Res<VirtualTime>,
    mut prepared: ResMut<PreparedControls>,
) {
    if prepared.0 != Some(now.frame) {
        advance_controls(frame, time.delta);
        prepared.0 = Some(now.frame);
    }
}

fn advance_fixed_controls(
    frame: ControlFrame,
    time: Res<FixedTime>,
    now: Res<RealTime>,
    mut prepared: ResMut<PreparedControls>,
) {
    advance_controls(frame, time.delta());
    prepared.0 = Some(now.frame);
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
        &'static GlobalTransform,
        Option<&'static mut CameraBrain2d>,
        Option<(&'static CameraInputTarget, &'static CameraControls2d)>,
    ),
>;

fn prepare_overrides(
    views: Res<CameraViews2d>,
    mut overrides: ResMut<CameraShotOverrides2d>,
    (time, now, mut last_frame): (Res<VirtualTime>, Res<RealTime>, Local<Option<u64>>),
    mut rigs: CameraRigExtraction,
    shots: VirtualCameras2d,
    mut cameras: Cameras,
    (mut index, mut roots, mut cuts): (ResMut<ShotIndex>, SpatialRoots, CameraCutReader),
) {
    let mut time = *time;
    if last_frame.replace(now.frame) == Some(now.frame) {
        time.delta = std::time::Duration::ZERO;
    }
    rigs.advance_shakes(&time);
    let mut frame_cuts = Vec::new();
    // The final viewport, globals and inherited visibility now belong to the same frame.
    cuts.for_each::<false>(|cut| frame_cuts.push(cut));
    if views.iter().next().is_some() {
        index_shots(&shots, &mut index);
    }
    for view in views.iter() {
        let entity = view.camera_entity;
        let Ok((camera, global, brain, controls)) = cameras.get_mut(entity) else {
            continue;
        };
        let Some(pose) = crate::projected_pose(global) else {
            continue;
        };
        let authored = CameraShot2d::new(pose, camera);
        let Some(fallback) = rigs.track(entity, view.id, authored, view.viewport, &time) else {
            continue;
        };
        let apply_controls = |mut shot: CameraShot2d| {
            if let Some((_, state)) = controls {
                shot.pose.translation += state.pan;
                shot.zoom *= state.log_zoom.exp();
            }
            shot
        };
        let shot = brain.map_or(fallback.0, |mut brain| {
            brain.advance(
                (&shots, &index),
                fallback,
                &mut roots,
                time.delta.as_secs_f64(),
                &frame_cuts,
                |shot| apply_controls(shot).mapping(view.viewport).is_some(),
            )
        });
        let shot = apply_controls(shot);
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
