use crate::{
    CameraBrain, CameraPresentationPoses, CameraShake, CameraShakeState, controls::EyeSolver,
};
use nara_app::{RealTime, VirtualTime};
use nara_core::Vec3;
use nara_ecs::{Entity, Query, Res, ResMut, SystemParam};
use nara_render_data::{Camera, CameraBinding, CameraShotOverrides, ShotOverride};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

#[cfg(feature = "3d")]
pub(super) fn publish_pbr_lenses(
    resolved: Res<crate::ResolvedCameraLenses>,
    mut active: ResMut<nara_render_data_3d::ActiveCameraLenses>,
) {
    active.0.extend(resolved.iter_dof());
}

/// The brain supplies the unshaken presentation pose. Shake is sampled once for the view.
#[derive(SystemParam)]
pub(super) struct CameraEffects3d<'w, 's> {
    time: Res<'w, VirtualTime>,
    now: Res<'w, RealTime>,
    brains: Query<'w, 's, &'static CameraBrain>,
    presentation: Res<'w, CameraPresentationPoses>,
    shakes: Query<'w, 's, (&'static CameraShake, &'static mut CameraShakeState)>,
}

pub(super) fn prepare_overrides(
    mut effects: CameraEffects3d,
    mut eyes: EyeSolver,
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
