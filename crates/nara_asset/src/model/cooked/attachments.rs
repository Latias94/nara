use nara_core::{LinearRgb, Vec3};

use crate::model::{
    ModelCamera, ModelCameraProjection, ModelLight, ModelLightKind, ModelLocalAxes,
};

use super::{
    CookedModelAssetError, InvalidCooked, Reader, reserve, write_floats, write_name, write_optional,
};

// Both attachments start with an optional name and three XYZ directions in right/up/forward order.
pub(super) fn write_camera(
    bytes: &mut Vec<u8>,
    camera: &ModelCamera,
) -> Result<(), CookedModelAssetError> {
    write_optional(bytes, camera.name.as_deref(), write_name)?;
    write_axes(bytes, camera.local_axes)?;
    match camera.projection {
        ModelCameraProjection::Perspective {
            vertical_fov,
            aspect_ratio,
            near,
            far,
        } => {
            reserve(bytes, 1 + 2 * size_of::<f32>())?;
            bytes.push(0);
            write_floats(bytes, [vertical_fov, near]);
            write_optional(bytes, aspect_ratio, write_float)?;
            write_optional(bytes, far, write_float)?;
        }
        ModelCameraProjection::Orthographic {
            half_width,
            half_height,
            near,
            far,
        } => {
            reserve(bytes, 1 + 4 * size_of::<f32>())?;
            bytes.push(1);
            write_floats(bytes, [half_width, half_height, near, far]);
        }
    }
    Ok(())
}

pub(super) fn read_camera(reader: &mut Reader<'_>) -> Result<ModelCamera, CookedModelAssetError> {
    let name = reader.optional(Reader::name)?;
    let local_axes = read_axes(reader)?;
    let projection = match reader.array()? {
        [0] => {
            let [vertical_fov, near] = reader.floats()?;
            ModelCameraProjection::Perspective {
                vertical_fov,
                near,
                aspect_ratio: reader.optional(Reader::float)?,
                far: reader.optional(Reader::float)?,
            }
        }
        [1] => {
            let [half_width, half_height, near, far] = reader.floats()?;
            ModelCameraProjection::Orthographic {
                half_width,
                half_height,
                near,
                far,
            }
        }
        _ => return Err(InvalidCooked("unknown model camera projection")),
    };
    Ok(ModelCamera {
        name,
        local_axes,
        projection,
    })
}

pub(super) fn write_light(
    bytes: &mut Vec<u8>,
    light: &ModelLight,
) -> Result<(), CookedModelAssetError> {
    write_optional(bytes, light.name.as_deref(), write_name)?;
    write_axes(bytes, light.local_axes)?;
    reserve(bytes, 4 * size_of::<f32>() + 1)?;
    let [r, g, b] = light.color.to_array();
    write_floats(bytes, [r, g, b, light.intensity]);
    match light.kind {
        ModelLightKind::Directional => bytes.push(0),
        ModelLightKind::Point { range } => {
            bytes.push(1);
            write_optional(bytes, range, write_float)?;
        }
        ModelLightKind::Spot {
            range,
            inner_angle,
            outer_angle,
        } => {
            bytes.push(2);
            reserve(bytes, 2 * size_of::<f32>())?;
            write_floats(bytes, [inner_angle, outer_angle]);
            write_optional(bytes, range, write_float)?;
        }
    }
    Ok(())
}

pub(super) fn read_light(reader: &mut Reader<'_>) -> Result<ModelLight, CookedModelAssetError> {
    let name = reader.optional(Reader::name)?;
    let local_axes = read_axes(reader)?;
    let color = LinearRgb::from(reader.floats::<3>()?);
    let intensity = reader.float()?;
    let kind = match reader.array()? {
        [0] => ModelLightKind::Directional,
        [1] => ModelLightKind::Point {
            range: reader.optional(Reader::float)?,
        },
        [2] => {
            let [inner_angle, outer_angle] = reader.floats()?;
            ModelLightKind::Spot {
                range: reader.optional(Reader::float)?,
                inner_angle,
                outer_angle,
            }
        }
        _ => return Err(InvalidCooked("unknown model light kind")),
    };
    Ok(ModelLight {
        name,
        local_axes,
        color,
        intensity,
        kind,
    })
}

fn write_axes(bytes: &mut Vec<u8>, axes: ModelLocalAxes) -> Result<(), CookedModelAssetError> {
    reserve(bytes, 9 * size_of::<f32>())?;
    for axis in [axes.right, axes.up, axes.forward] {
        write_floats(bytes, axis.to_array());
    }
    Ok(())
}

fn read_axes(reader: &mut Reader<'_>) -> Result<ModelLocalAxes, CookedModelAssetError> {
    Ok(ModelLocalAxes {
        right: Vec3::from_array(reader.floats()?),
        up: Vec3::from_array(reader.floats()?),
        forward: Vec3::from_array(reader.floats()?),
    })
}

pub(super) fn write_float(bytes: &mut Vec<u8>, value: f32) -> Result<(), CookedModelAssetError> {
    reserve(bytes, size_of::<f32>())?;
    write_floats(bytes, [value]);
    Ok(())
}
