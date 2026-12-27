pub use nara_input::replay::CanonicalDigest;

use nara_ecs::{Entity, World};
use nara_scene_data::{EntityIdentity, EntityOrderKey};

use crate::NetError;
use nara_reflect::{ComponentValue, Schema, TypeSchema};
fn normalize_f32(value: f32) -> Result<f32, NetError> {
    if !value.is_finite() {
        return Err(NetError::NonFinite);
    }
    Ok(value + 0.0)
}
pub(crate) fn encode_value<T: Schema>(schema: &TypeSchema, value: &T) -> Result<Vec<u8>, NetError> {
    let mut value = value.encode_component()?;
    normalize(&mut value)?;
    Ok(schema.encode_postcard_value(&value)?)
}

fn normalize(value: &mut ComponentValue) -> Result<(), NetError> {
    match value {
        ComponentValue::F64(value) if value.get() == 0.0 => {
            *value = nara_reflect::ComponentFloat::new(0.0).expect("finite zero");
        }
        ComponentValue::PackedF32(values) => {
            for value in values {
                *value = normalize_f32(*value)?;
            }
        }
        ComponentValue::List(values) => {
            for value in values {
                normalize(value)?;
            }
        }
        ComponentValue::Map(values) => {
            for value in values.values_mut() {
                normalize(value)?;
            }
        }
        _ => {}
    }
    Ok(())
}
pub(super) fn entity_order(world: &World, entity: Entity) -> EntityOrderKey {
    EntityOrderKey::new(entity, world.get::<EntityIdentity>(entity))
}

pub(super) fn push_rotation(
    digest: &mut CanonicalDigest,
    value: nara_core::Quat,
) -> Result<(), crate::NetError> {
    for channel in nara_core::canonical_quat_hemisphere(value).ok_or(crate::NetError::NonFinite)? {
        digest.push_f32(channel)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Quat;

    fn rotation_digest(value: Quat) -> [u8; 32] {
        let mut digest = CanonicalDigest::new("rotation");
        push_rotation(&mut digest, value).unwrap();
        digest.finish()
    }

    #[test]
    fn hemisphere_and_signed_zeros_are_canonical() {
        for value in [
            Quat::from_rotation_z(3.5),
            Quat::from_xyzw(-1.0, 2.0, 3.0, 0.0),
            Quat::from_xyzw(0.0, -2.0, 3.0, -0.0),
            Quat::from_xyzw(-0.0, 0.0, -3.0, 0.0),
            Quat::from_xyzw(-0.0, -0.0, -0.0, -0.0),
        ] {
            assert_eq!(rotation_digest(value), rotation_digest(-value));
        }
        assert_eq!(
            rotation_digest(Quat::from_xyzw(-0.0, -0.0, -0.0, -0.0)),
            rotation_digest(Quat::from_xyzw(0.0, 0.0, 0.0, 0.0))
        );
        assert_ne!(
            rotation_digest(Quat::IDENTITY),
            rotation_digest(Quat::from_xyzw(0.0, 0.0, 0.0, 2.0))
        );
    }

    #[test]
    fn nonfinite_group_leaves_digest_unchanged() {
        for channel in 0..4 {
            for invalid in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                let mut values = [1.0; 4];
                values[channel] = invalid;
                let mut digest = CanonicalDigest::new("rotation");
                assert!(matches!(
                    push_rotation(&mut digest, Quat::from_array(values)),
                    Err(crate::NetError::NonFinite)
                ));
                assert_eq!(digest.finish(), CanonicalDigest::new("rotation").finish());
            }
        }
    }
}
