//! NGLY v1 uses little-endian integers, u32 lengths, strict presence bytes and
//! explicit u8 variant tags. Fields follow the frozen spec order.
use crate::*;
use nara_core::wire::{BoundedByteWriter, ByteReader};

mod codec;
pub(crate) mod validation;
use codec::{Decoder, Wire};

/// The digest covers the canonical NGLY payload, excluding its container.
pub(crate) fn catalog_digest(bytes: &[u8]) -> CatalogDigest {
    CatalogDigest(*blake3::hash(bytes).as_bytes())
}

/// Only the authoring layer may repair ordering.
pub fn encode_cooked(catalog: &GameplayCatalogSpec) -> Result<Vec<u8>, GameplayError> {
    validation::validate(catalog)?;
    encode_validated(catalog)
}

pub(crate) fn encode_validated(catalog: &GameplayCatalogSpec) -> Result<Vec<u8>, GameplayError> {
    let mut out = BoundedByteWriter::new(GameplayLimits::MAX.max_cooked_bytes);
    out.put_bytes(&MAGIC)?;
    out.put_u16(VERSION)?;
    out.put_u16(0)?;
    out.put_u32(0)?;
    catalog.write(&mut out)?;
    Ok(out.into_bytes())
}

pub fn decode_cooked(bytes: &[u8]) -> Result<GameplayCatalogAsset, GameplayError> {
    let mut input = Decoder {
        reader: ByteReader::bounded(bytes, GameplayLimits::MAX.max_cooked_bytes)?,
        size: bytes.len(),
        remaining: GameplayLimits::MAX.max_records,
    };
    input.reader.expect_header(&MAGIC, VERSION)?;
    if input.reader.u16()? != 0 || input.reader.u32()? != 0 {
        return Err(input.invalid("nonzero flags or reserved field"));
    }
    let spec = GameplayCatalogSpec::read(&mut input)?;
    input.reader.finish()?;
    validation::validate(&spec)?;
    Ok(GameplayCatalogAsset {
        spec,
        digest: catalog_digest(bytes),
    })
}

pub fn validate_cooked(bytes: &[u8]) -> Result<(), GameplayError> {
    decode_cooked(bytes).map(|_| ())
}

pub const MAGIC: [u8; 4] = *b"NGLY";

pub const VERSION: u16 = 1;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn isolated_header_is_not_a_catalog() {
        let header = [78, 71, 76, 89, 1, 0, 0, 0, 0, 0, 0, 0];
        assert!(validate_cooked(&header).is_err());
        assert!(decode_cooked(&header).is_err());
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use crate::fixture::*;
    use std::num::NonZeroU32;

    #[test]
    fn deferred_expiration_starts_a_new_depth_one_chain() {
        let mut spec = sample_catalog_spec();
        let prototype = spec.effects[0].clone();
        spec.effects[0].duration = EffectDuration::Finite(NonZeroU32::MIN);
        for i in 1..=9 {
            let id = EffectId(format!("instant{i}"));
            spec.effects.last_mut().unwrap().on_expire.push(id.clone());
            spec.effects.push(GameplayEffectSpec {
                id,
                ..prototype.clone()
            });
            if i == 8 {
                let catalog = decode_cooked(&encode_cooked(&spec).unwrap()).unwrap();
                let mut state = GameplayState::new(catalog.binding());
                let actor = *sample_gameplay_state().actors.keys().next().unwrap();
                state
                    .actors
                    .insert(actor, GameplayActor::new(actor, &catalog));
                effects::apply_effect(&catalog, &mut state, actor, actor, &"heal".into()).unwrap();
                state.sim_tick = SimTick(1);
                effects::expire(&catalog, &mut state, &mut GameplayTickOutput::default()).unwrap();
                assert!(state.actors[&actor].effects.is_empty());
            }
        }
        assert!(matches!(
            encode_cooked(&spec),
            Err(GameplayError::LimitExceeded {
                budget: "reaction depth",
                actual: 9,
                ..
            })
        ));
        assert!(decode_cooked(&encode_validated(&spec).unwrap()).is_err());
        // Nine instant nodes fit at command depth zero, but not when a point starts at one.
        let mut direct = spec.clone();
        direct.effects[0].on_expire.clear();
        encode_cooked(&direct).unwrap();
        direct.abilities[0].events[0].kind = PointEventKind::ApplyEffect("instant1".into());
        assert!(matches!(
            encode_cooked(&direct),
            Err(GameplayError::LimitExceeded {
                budget: "reaction depth",
                actual: 9,
                ..
            })
        ));
        spec.effects[5].duration = EffectDuration::Finite(NonZeroU32::MIN);
        encode_cooked(&spec).unwrap();
    }

    #[test]
    fn groups_round_trip_and_shared_pulses_require_identical_damage() {
        let mut spec = sample_catalog_spec();
        spec.effects[0].duration = EffectDuration::Infinite;
        let policy = |n| {
            Some(StackingPolicy::ReplaceStrongest {
                group: "x".repeat(n),
                strength: i32::MIN,
            })
        };
        for n in [0, 129] {
            spec.effects[0].stacking = policy(n);
            assert!(encode_cooked(&spec).is_err());
        }
        spec.effects[0].stacking = policy(128);
        assert_eq!(
            decode_cooked(&encode_cooked(&spec).unwrap())
                .unwrap()
                .spec(),
            &spec
        );
        let mut second = spec.abilities[0].windows[0].clone();
        second.ordinal = 2;
        second.id = "tip".into();
        second.start = ActionTick(3);
        let WindowKind::Hitbox(h) = &mut second.kind else {
            unreachable!()
        };
        h.damage.amount = GameplayValue::ONE;
        spec.abilities[0].windows.push(second);
        encode_cooked(&spec).unwrap();
        spec.abilities[0].windows[1].start = ActionTick(2);
        assert!(encode_cooked(&spec).is_err());
        assert!(decode_cooked(&encode_validated(&spec).unwrap()).is_err());
    }
}
