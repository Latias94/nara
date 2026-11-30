use baozi::{
    Scene,
    scene::{CameraId, CameraProjection, LightId, LightKind, LocalAxes},
};
use nara_asset::{
    ImportError,
    model::{ModelCamera, ModelCameraProjection, ModelLight, ModelLightKind, ModelLocalAxes},
};
use nara_core::Vec3;

use super::UnsupportedGeometry;

pub(super) fn camera(scene: &Scene, ids: &[CameraId]) -> Result<Option<ModelCamera>, ImportError> {
    let id = match ids {
        [] => return Ok(None),
        &[id] => id,
        _ => return unsupported("multiple cameras on one node"),
    };
    let camera = &scene[id];
    let projection = match camera.projection {
        CameraProjection::Perspective {
            yfov,
            aspect_ratio,
            znear,
            zfar,
        } => ModelCameraProjection::Perspective {
            vertical_fov: yfov,
            aspect_ratio,
            near: znear,
            far: zfar,
        },
        CameraProjection::Orthographic {
            xmag,
            ymag,
            znear,
            zfar,
        } => ModelCameraProjection::Orthographic {
            half_width: xmag,
            half_height: ymag,
            near: znear,
            far: zfar,
        },
        _ => return unsupported("the authored camera projection"),
    };
    if camera.physical_optics.is_some() {
        return unsupported("physical camera optics");
    }
    Ok(Some(ModelCamera {
        name: camera.name.clone(),
        local_axes: axes(camera.local_axes),
        projection,
    }))
}

pub(super) fn light(scene: &Scene, ids: &[LightId]) -> Result<Option<ModelLight>, ImportError> {
    let id = match ids {
        [] => return Ok(None),
        &[id] => id,
        _ => return unsupported("multiple lights on one node"),
    };
    let light = &scene[id];
    let kind = match light.kind {
        LightKind::Directional => ModelLightKind::Directional,
        LightKind::Point { range } => ModelLightKind::Point { range },
        LightKind::Spot {
            range,
            inner_cone_angle,
            outer_cone_angle,
        } => ModelLightKind::Spot {
            range,
            inner_angle: inner_cone_angle,
            outer_angle: outer_cone_angle,
        },
        _ => return unsupported("the authored light kind"),
    };
    if light.attenuation.is_some() {
        return unsupported("legacy light attenuation");
    }
    Ok(Some(ModelLight {
        name: light.name.clone(),
        local_axes: axes(light.local_axes),
        color: Vec3::from_array(light.color),
        intensity: light.intensity,
        kind,
    }))
}

fn axes(axes: LocalAxes) -> ModelLocalAxes {
    let direction = |axis: baozi::scene::Axis| Vec3::from_array(axis.as_vec3().to_array());
    ModelLocalAxes {
        right: direction(axes.right),
        up: direction(axes.up),
        forward: direction(axes.forward),
    }
}

fn unsupported<T>(feature: &'static str) -> Result<T, ImportError> {
    Err(ImportError::adapter(UnsupportedGeometry(feature)))
}
