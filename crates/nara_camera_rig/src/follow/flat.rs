use super::CameraRigExtraction;
use crate::{
    CAMERA_RIG_PLUGIN_ID, Camera, CameraBrain, CameraFollow, CameraInputTarget, CameraProjection,
    CameraShot, CameraTracking,
    blend::ShotIndex,
    director::{Candidates, index_shots},
    input::{CameraInput, RoutedInput},
};
use nara_app::{App, FixedTime, PluginError, RealTime, VirtualTime};
use nara_core::{Affine2, Vec2, ViewportRect, orthographic_half_extents};
use nara_ecs::{
    Component, Local, On, Query, Res, ResMut, Resource, SystemParam, bevy_ecs::lifecycle::Remove,
};
use nara_render_data::{CameraBinding, CameraPresentationPoses, CameraShotOverrides, ShotOverride};
use nara_render_frame::{CameraViewIdentity, ViewMapping2d};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, SpatialRoots};
use nara_window::PrimaryWindowId;

pub(crate) fn install_follow(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<PreparedControls>()?;
    app.register_required_components::<CameraInputTarget, CameraControls>(CAMERA_RIG_PLUGIN_ID)?;
    app.register_required_components::<CameraFollow, CameraTracking>(CAMERA_RIG_PLUGIN_ID)?;
    app.add_observer(reset_removed_input)?;
    Ok(())
}

#[derive(Default, Component)]
#[component(clone_behavior = Ignore)]
pub(crate) struct CameraControls {
    input: RoutedInput,
    pan: Vec2,
    log_zoom: f32,
}

impl CameraControls {
    fn integrate(&mut self, motion: Option<Vec2>, wheel: f32) {
        if let Some(pan) = motion
            .map(|motion| self.pan - motion)
            .filter(|pan| pan.is_finite())
        {
            self.pan = pan;
        }
        if wheel.is_finite() {
            self.log_zoom = (self.log_zoom + 0.12 * wheel).clamp(-4.0, 4.0);
        }
    }
}

fn reset_removed_input(
    event: On<Remove<CameraInputTarget>>,
    mut controls: Query<&mut CameraControls>,
) {
    if let Ok(mut state) = controls.get_mut(event.entity) {
        *state = CameraControls::default();
    }
}

type ControlCameras<'w, 's> = Query<
    'w,
    's,
    (
        &'static Camera,
        &'static CameraViewIdentity<Camera>,
        Option<&'static CameraBinding>,
        Option<&'static InheritedVisibility>,
        &'static CameraInputTarget,
        &'static mut CameraControls,
    ),
>;

#[derive(SystemParam)]
pub(crate) struct ControlFrame<'w, 's> {
    input: CameraInput<'w, 's>,
    primary: Option<Res<'w, PrimaryWindowId>>,
    cameras: ControlCameras<'w, 's>,
}

#[derive(Default, Resource)]
pub(crate) struct PreparedControls(Option<u64>);

pub(crate) fn advance_frame_controls(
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

pub(crate) fn advance_fixed_controls(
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
    for (camera, identity, binding, visibility, &target, mut state) in &mut frame.cameras {
        if camera.flat().is_none() {
            *state = Default::default();
            continue;
        }
        let active = camera.is_active(binding, visibility, false);
        let window = camera.target.window_id(primary);
        let route = (active && Some(target.window_id()) == window).then_some(target);
        let controls = state.input.sample(&frame.input, route);
        if delta.is_zero() || route.is_none() {
            continue;
        }
        let motion = identity
            .id()
            .filter(|_| controls.pan != Vec2::ZERO)
            .and_then(|view| {
                frame
                    .input
                    .views
                    .world_delta_2d(target.window_id(), view, controls.pan)
            });
        state.integrate(motion, controls.wheel);
    }
}

type Cameras<'w, 's> = Query<
    'w,
    's,
    (
        &'static Camera,
        &'static GlobalTransform,
        Option<&'static mut CameraBrain>,
        Option<(&'static CameraInputTarget, &'static CameraControls)>,
    ),
>;

/// Viewport-specific working values for group framing and screen-space controls.
#[derive(Clone, Copy)]
pub(super) struct FlatFrame {
    pub pose: Affine2,
    pub viewport_height: f32,
    pub zoom: f32,
    pub near: f32,
    pub far: f32,
}
impl FlatFrame {
    fn from_shot(shot: CameraShot) -> Option<Self> {
        let CameraProjection::Orthographic {
            height,
            zoom,
            near,
            far,
        } = shot.projection
        else {
            return None;
        };
        Some(Self {
            pose: shot.pose.flat()?,
            viewport_height: height,
            zoom,
            near,
            far,
        })
    }
    fn shot(self) -> CameraShot {
        CameraShot::new(
            self.pose,
            CameraProjection::Orthographic {
                height: self.viewport_height,
                zoom: self.zoom,
                near: self.near,
                far: self.far,
            },
        )
    }
    pub(super) fn half_view(self, viewport: ViewportRect) -> Option<Vec2> {
        orthographic_half_extents(self.viewport_height / self.zoom, viewport)
    }
    fn mapping(self, viewport: ViewportRect) -> Option<ViewMapping2d> {
        ViewMapping2d::orthographic_lens(
            self.pose.into(),
            self.viewport_height,
            self.zoom,
            viewport,
        )
    }
}
#[cfg(not(feature = "2d"))]
type HeadlessView = (
    nara_ecs::Entity,
    &'static Camera,
    &'static mut CameraViewIdentity<Camera>,
    Option<&'static CameraBinding>,
    &'static InheritedVisibility,
);
#[derive(SystemParam)]
pub(crate) struct FlatViews<'w, 's> {
    #[cfg(feature = "2d")]
    views: Option<Res<'w, nara_render_frame::PreparedFlatViews>>,
    #[cfg(not(feature = "2d"))]
    cameras: Query<'w, 's, HeadlessView>,
    buffer: Local<
        's,
        Vec<(
            nara_ecs::Entity,
            nara_render_frame::RenderViewId,
            ViewportRect,
        )>,
    >,
}
impl FlatViews<'_, '_> {
    fn collect(&mut self) {
        self.buffer.clear();
        #[cfg(feature = "2d")]
        self.buffer.extend(
            self.views
                .iter()
                .flat_map(|views| views.iter())
                .map(|v| (v.camera_entity, v.id, v.viewport)),
        );
        // Headless evaluation needs an explicit viewport when there is no Flat adapter.
        #[cfg(not(feature = "2d"))]
        for (e, c, id, binding, visible) in &mut self.cameras {
            if c.flat().is_some()
                && c.is_active(binding, Some(visible), false)
                && let Some(v) = c.viewport
                && let Some(id) = CameraViewIdentity::acquire(id)
            {
                self.buffer.push((e, id, v))
            }
        }
    }
}
pub(crate) fn prepare_flat(
    mut views: FlatViews,
    mut overrides: ResMut<CameraShotOverrides>,
    (time, now, mut last_frame): (Res<VirtualTime>, Res<RealTime>, Local<Option<u64>>),
    mut rigs: CameraRigExtraction,
    shots: Candidates,
    mut cameras: Cameras,
    (mut index, mut roots, presentation, mut observers): (
        Local<ShotIndex>,
        SpatialRoots,
        Res<CameraPresentationPoses>,
        ResMut<crate::ViewVolumeObservers>,
    ),
) {
    rigs.prune_confiners();
    let mut time = *time;
    if last_frame.replace(now.frame) == Some(now.frame) {
        time.delta = std::time::Duration::ZERO;
    }
    views.collect();
    if views.buffer.is_empty() {
        return;
    }
    index_shots(&shots, &mut index);
    for &(entity, id, viewport) in views.buffer.iter() {
        let Ok((camera, global, brain, controls)) = cameras.get_mut(entity) else {
            continue;
        };
        let Some(config) = camera.flat() else {
            continue;
        };
        let canonical_z = global.translation().z;
        let global = GlobalTransform::from_affine(presentation.resolve(entity, global));
        let Some(pose) = crate::projected_pose(&global) else {
            continue;
        };
        let Some(authored) = FlatFrame::from_shot(CameraShot::new(pose, camera.projection)) else {
            continue;
        };
        let Some((fallback, origin)) = rigs.track(entity, id, authored, viewport, &time) else {
            continue;
        };
        let apply = |mut shot: FlatFrame| {
            if let Some((_, state)) = controls {
                shot.pose.translation += state.pan;
                shot.zoom *= state.log_zoom.exp();
            }
            shot
        };
        let mut shot = fallback;
        if let Some(mut brain) = brain {
            let dt = brain.delta(now.frame, time.delta.as_secs_f64());
            let (selected, retargeted, _) = brain.select_shot(
                &shots,
                &index,
                (fallback.shot(), origin),
                &mut roots,
                |(_, settings, global, ..), _| {
                    let valid = |v: &f32| v.is_finite() && *v > 0.;
                    let frame = FlatFrame {
                        pose: crate::projected_pose(global)?,
                        viewport_height: settings
                            .height
                            .filter(valid)
                            .unwrap_or(fallback.viewport_height),
                        zoom: settings.zoom.filter(valid).unwrap_or(fallback.zoom),
                        ..fallback
                    };
                    apply(frame).mapping(viewport)?;
                    Some(frame.shot())
                },
            );
            let dt = brain.presentation_delta(dt, retargeted);
            brain
                .blend_state_mut()
                .sample(dt, selected, CameraShot::mix_in_progress);
            shot = brain
                .current_shot()
                .and_then(FlatFrame::from_shot)
                .unwrap_or(fallback);
        }
        let shot = apply(shot);
        if let Some(half) = shot.half_view(viewport) {
            let ppu = config
                .pixel_art
                .filter(|p| p.pixel_snap)
                .map(|_| viewport.physical_height as f32 / (shot.viewport_height / shot.zoom));
            let shake = rigs.shake(entity, &time);
            let pose = rigs.display_pose(entity, shot.pose, half, shake, ppu);
            if let Some(mapping) = (FlatFrame { pose, ..shot })
                .mapping(viewport)
                .or_else(|| shot.mapping(viewport))
            {
                let eye = if shake == Affine2::IDENTITY {
                    pose
                } else {
                    rigs.display_pose(entity, shot.pose, half, Affine2::IDENTITY, ppu)
                };
                observers.0.insert(
                    id,
                    nara_render_data::VolumeObserver::Eye {
                        position: eye.translation.extend(canonical_z),
                        exempt: roots.is_exempt(entity),
                    },
                );
                overrides.insert(entity, ShotOverride::Flat(mapping));
            }
        }
    }
}

#[test]
fn malformed_input_does_not_poison_pan_or_zoom() {
    let mut controls = CameraControls::default();
    controls.integrate(Some(Vec2::splat(f32::NAN)), f32::NAN);
    controls.integrate(Some(Vec2::ONE), 1.);
    assert_eq!(controls.pan, -Vec2::ONE);
    assert_eq!(controls.log_zoom, 0.12);
}
