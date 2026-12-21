pub use nara_input::replay::CanonicalDigest;

use nara_ecs::{Entity, World};
use nara_scene_data::{EntityIdentity, EntityOrderKey};

use crate::NetTick;

/// Digests are labeled with the tick whose simulation has completed. `predicted` stores
/// the first speculative result. `confirmed` stores the final result after replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncDigestRecord {
    pub tick: NetTick,
    pub predicted: Option<[u8; 32]>,
    pub confirmed: Option<[u8; 32]>,
    pub authoritative: Option<[u8; 32]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("desync at {tick:?}: local {local_digest:02x?}, remote {remote_digest:02x?}")]
pub struct DesyncReport {
    pub tick: NetTick,
    pub local_digest: [u8; 32],
    pub remote_digest: [u8; 32],
}

pub(super) fn entity_order(world: &World, entity: Entity) -> EntityOrderKey {
    EntityOrderKey::new(entity, world.get::<EntityIdentity>(entity))
}

pub(super) fn push_rotation(
    digest: &mut CanonicalDigest,
    value: nara_core::Quat,
) -> Result<(), crate::NetError> {
    if !value.is_finite() {
        return Err(crate::NetError::NonFinite);
    }
    let [first, second, third, scalar] = value.to_array();
    let flip = scalar < 0.0
        || scalar == 0.0
            && (first < 0.0 || first == 0.0 && (second < 0.0 || second == 0.0 && third < 0.0));
    for channel in (if flip { -value } else { value }).to_array() {
        digest.push_f32(if channel == 0.0 { 0.0 } else { channel })?;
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
