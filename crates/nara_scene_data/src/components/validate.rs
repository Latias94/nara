use nara_reflect::{ComponentCodecError, ComponentValueRef, Schema};

use super::{
    CameraSource, Collider3dSource, Fog3dSource, ModelScene3dSource, ReflectionProbe3dSource,
    SpatialAudio3d, SpotLight, TilemapSource,
};

/// Checks semantic constraints on built-in authored components before encoding.
pub fn validate_builtin_component(
    id: &str,
    value: ComponentValueRef<'_>,
) -> Result<(), ComponentCodecError> {
    match id {
        super::ColliderSource::COMPONENT_ID => {
            super::ColliderShapeSource::from(super::ColliderSource::decode_component(value)?)
                .validate()
        }
        super::ColliderGeometrySource::COMPONENT_ID => {
            super::ColliderGeometrySource::decode_component(value)?
                .shape
                .validate()
        }
        super::SpriteSource::COMPONENT_ID => {
            let sprite = super::SpriteSource::decode_component(value)?;
            if sprite.anchor.is_some_and(|v| !v.is_finite())
                || sprite.y_sort_offset.is_some_and(|v| !v.is_finite())
            {
                return Err(ComponentCodecError::invalid_field(
                    "anchor",
                    "finite sprite anchors",
                ));
            }
            if sprite.source_rect.is_some_and(|r| {
                !r.is_finite()
                    || r.x < 0.0
                    || r.y < 0.0
                    || r.z <= 0.0
                    || r.w <= 0.0
                    || r.x + r.z > 1.0
                    || r.y + r.w > 1.0
            }) {
                return Err(ComponentCodecError::invalid_field(
                    "source_rect",
                    "a positive UV rectangle within the atlas",
                ));
            }
            Ok(())
        }
        super::Sprite3dSource::COMPONENT_ID => {
            super::Sprite3dSource::decode_component(value)?.validate()
        }
        TilemapSource::COMPONENT_ID => TilemapSource::decode_component(value)?
            .validate()
            .map_err(|error| ComponentCodecError::Message(error.to_string())),
        CameraSource::COMPONENT_ID => CameraSource::decode_component(value)?.validate(),
        Collider3dSource::COMPONENT_ID => Collider3dSource::decode_component(value)?.validate(),
        ModelScene3dSource::COMPONENT_ID => {
            let model = ModelScene3dSource::decode_component(value)?;
            model.animation_root()?;
            model.collider_mode()?;
            Ok(())
        }
        SpotLight::COMPONENT_ID => {
            let light = SpotLight::decode_component(value)?;
            if light.inner_angle > light.outer_angle
                || light.outer_angle > std::f32::consts::FRAC_PI_2
            {
                return Err(ComponentCodecError::invalid_field(
                    "outer_angle",
                    "an outer angle from the inner angle to π/2",
                ));
            }
            Ok(())
        }
        Fog3dSource::COMPONENT_ID => {
            let fog = Fog3dSource::decode_component(value)?;
            if fog.mode == "linear" && fog.end <= fog.start {
                return Err(ComponentCodecError::invalid_field(
                    "end",
                    "a distance greater than fog start",
                ));
            }
            Ok(())
        }
        ReflectionProbe3dSource::COMPONENT_ID => {
            let probe = ReflectionProbe3dSource::decode_component(value)?;
            if !probe.half_extents.is_finite() || probe.half_extents.min_element() <= 0.0 {
                return Err(ComponentCodecError::invalid_field(
                    "half_extents",
                    "positive box half extents",
                ));
            }
            Ok(())
        }
        SpatialAudio3d::COMPONENT_ID => {
            let audio = SpatialAudio3d::decode_component(value)?;
            if audio.max_distance <= audio.min_distance {
                return Err(ComponentCodecError::invalid_field(
                    "max_distance",
                    "a distance greater than min_distance",
                ));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
