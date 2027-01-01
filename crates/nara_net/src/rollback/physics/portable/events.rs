//! One versioned section per solver. Each stream carries the committed log followed by
//! the pending queue. Pair order and solver substep order are part of simulation state.
use std::collections::HashMap;

use nara_app::{FixedEventLog, FixedTime};
use nara_ecs::{Entity, Message, Messages, World};

use crate::rollback::{scope::network_key, topology::identity};
use crate::{
    NetError,
    participant::PortableParticipant,
    rollback::{
        RollbackLocal,
        physics::{fields::EventPair, participant::required},
    },
    schema::Reader,
};
use nara_scene_data::EntityIdentity;

pub(in crate::rollback::physics) trait EventWire:
    EventPair + Message + Copy
{
    fn write_payload(&self, out: &mut Vec<u8>) -> Result<(), NetError>;
    fn read_payload(pair: [Entity; 2], input: &mut Reader<'_>) -> Result<Self, NetError>;
}

pub(in crate::rollback::physics) trait PayloadField: Sized {
    fn append_to(self, out: &mut Vec<u8>) -> Result<(), NetError>;
    fn read_from(input: &mut Reader<'_>) -> Result<Self, NetError>;
}

impl PayloadField for bool {
    fn append_to(self, out: &mut Vec<u8>) -> Result<(), NetError> {
        out.push(u8::from(self));
        Ok(())
    }
    fn read_from(input: &mut Reader<'_>) -> Result<Self, NetError> {
        match input.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(invalid()),
        }
    }
}

impl PayloadField for f32 {
    fn append_to(self, out: &mut Vec<u8>) -> Result<(), NetError> {
        if !self.is_finite() {
            return Err(NetError::NonFinite);
        }
        out.extend(self.to_le_bytes());
        Ok(())
    }
    fn read_from(input: &mut Reader<'_>) -> Result<Self, NetError> {
        let value = Self::from_le_bytes(input.array()?);
        if !value.is_finite() {
            return Err(NetError::NonFinite);
        }
        Ok(value)
    }
}

macro_rules! vector {
    ($vector:ty, $size:literal) => {
        impl PayloadField for $vector {
            fn append_to(self, out: &mut Vec<u8>) -> Result<(), NetError> {
                for value in self.to_array() {
                    value.append_to(out)?;
                }
                Ok(())
            }
            fn read_from(input: &mut Reader<'_>) -> Result<Self, NetError> {
                let mut values = [0.; $size];
                for value in &mut values {
                    *value = f32::read_from(input)?;
                }
                Ok(Self::from_array(values))
            }
        }
    };
}
vector!(nara_core::Vec2, 2);
vector!(nara_core::Vec3, 3);

fn invalid() -> NetError {
    NetError::PortableCheckpoint("invalid Baryx event stream or entity binding".into())
}

type Identities = HashMap<[u8; 17], Entity>;

fn candidate_identities(world: &World) -> Result<Identities, NetError> {
    let mut table = HashMap::new();
    for row in world.archetypes().iter().flat_map(|arch| arch.entities()) {
        let entity = row.id();
        if world.get::<RollbackLocal>(entity).is_some()
            || (world.get::<EntityIdentity>(entity).is_none()
                && network_key(world, entity)?.is_none())
        {
            continue;
        }
        if table.insert(identity(world, entity)?, entity).is_some() {
            return Err(invalid());
        }
    }
    Ok(table)
}

/// Both endpoints must remain addressable through the checkpoint window, including
/// Stopped and Exited events. Despawning on the event tick loses the portable identity.
/// Reject the export instead of dropping an event that participates in the digest.
fn write_stream<'a, M: EventWire>(
    world: &World,
    out: &mut Vec<u8>,
    events: impl ExactSizeIterator<Item = &'a M>,
) -> Result<(), NetError> {
    let count = u32::try_from(events.len()).map_err(|_| invalid())?;
    out.extend(count.to_le_bytes());
    for event in events {
        for entity in event.pair() {
            if !world.entities().contains_spawned(entity)
                || world.get::<RollbackLocal>(entity).is_some()
            {
                return Err(invalid());
            }
            out.extend(identity(world, entity)?);
        }
        event.write_payload(out)?;
    }
    Ok(())
}

fn read_stream<M: EventWire>(
    input: &mut Reader<'_>,
    table: &Identities,
) -> Result<Vec<M>, NetError> {
    let count = input.u32()? as usize;
    // A transition is the smallest event, with two tagged identities and a flag.
    // Never reserve from an unvalidated count supplied by a remote peer.
    if count > input.0.len() / 35 {
        return Err(invalid());
    }
    let mut events = Vec::new();
    for _ in 0..count {
        let mut resolve = || {
            table
                .get(&input.array::<17>()?)
                .copied()
                .ok_or_else(invalid)
        };
        let pair = [resolve()?, resolve()?];
        events.push(M::read_payload(pair, input)?);
    }
    Ok(events)
}

fn export_pair<M: EventWire>(world: &World, tick: u64, out: &mut Vec<u8>) -> Result<(), NetError> {
    write_stream(
        world,
        out,
        required::<FixedEventLog<M>>(world)?.at(tick).iter(),
    )?;
    write_stream(
        world,
        out,
        required::<Messages<M>>(world)?.iter_current_update_messages(),
    )
}

fn install_pair<M: EventWire>(
    world: &mut World,
    tick: u64,
    input: &mut Reader<'_>,
    table: &Identities,
) -> Result<(), NetError> {
    let events = read_stream::<M>(input, table)?;
    let pending = read_stream::<M>(input, table)?;
    FixedEventLog::<M>::install(world, tick, events, pending)?;
    Ok(())
}

macro_rules! section {
    ($name:ident, $key:literal, $($event:path),+ $(,)?) => {
        pub(super) struct $name;
        impl PortableParticipant for $name {
            fn section_id(&self) -> &'static str { $key }
            fn export(&self, world: &World) -> Result<Vec<u8>, NetError> {
                let tick = required::<FixedTime>(world)?.tick();
                let mut out = tick.to_le_bytes().to_vec();
                $(export_pair::<$event>(world, tick, &mut out)?;)+
                Ok(out)
            }
            fn import(&self, world: &mut World, bytes: &[u8]) -> Result<(), NetError> {
                let mut input = Reader(bytes);
                let tick = input.u64()?;
                if tick != required::<FixedTime>(world)?.tick() {return Err(invalid());}
                let table = candidate_identities(world)?;
                // This world is disposable until all sections and the canonical digest agree.
                $(install_pair::<$event>(world, tick, &mut input, &table)?;)+
                input.finish()
            }
        }
    };
}

#[cfg(feature = "baryx-2d")]
section!(
    Planar,
    "baryx-2d.events.v1",
    nara_physics2d::CollisionEvent2d,
    nara_physics2d::SensorEvent2d,
    nara_physics2d::PhysicsAreaEvent2d,
    nara_physics2d::ContactEvent2d,
    nara_physics2d::ContactForceEvent2d,
    nara_physics2d::ImpactEvent2d,
);
#[cfg(feature = "baryx-3d")]
section!(
    Spatial,
    "baryx-3d.events.v1",
    nara_physics3d::CollisionEvent3d,
    nara_physics3d::SensorEvent3d,
    nara_physics3d::PhysicsAreaEvent3d,
    nara_physics3d::ContactEvent3d,
    nara_physics3d::ContactForceEvent3d,
    nara_physics3d::ImpactEvent3d,
);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rollback::RollbackIdentity;
    use reelback_core::EntityKey;

    #[test]
    fn non_finite_payloads_fail_in_both_directions() {
        for v in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(matches!(v.append_to(&mut vec![]), Err(NetError::NonFinite)));
            assert!(matches!(
                nara_core::Vec3::new(1., v, 2.).append_to(&mut vec![]),
                Err(NetError::NonFinite)
            ));
            assert!(matches!(
                f32::read_from(&mut Reader(&v.to_le_bytes())),
                Err(NetError::NonFinite)
            ));
        }
    }

    #[test]
    fn terminal_events_require_retained_endpoints() {
        let mut world = World::new();
        let [a, b] = [1, 2].map(|id| {
            world
                .spawn(RollbackIdentity(EntityKey::try_from_raw(id, 1).unwrap()))
                .id()
        });
        let check = |w: &World, live: bool| {
            let result = |r: Result<(), NetError>| {
                if live {
                    r.unwrap()
                } else {
                    assert!(matches!(r, Err(NetError::PortableCheckpoint(_))))
                }
            };
            #[cfg(feature = "baryx-2d")]
            {
                use nara_physics2d::{CollisionEvent2d, PhysicsAreaEvent2d, SensorEvent2d};
                result(write_stream(
                    w,
                    &mut vec![],
                    [CollisionEvent2d::Stopped { a, b }].iter(),
                ));
                result(write_stream(
                    w,
                    &mut vec![],
                    [SensorEvent2d::Exited { a, b }].iter(),
                ));
                result(write_stream(
                    w,
                    &mut vec![],
                    [PhysicsAreaEvent2d::Exited { area: a, body: b }].iter(),
                ));
            }
            #[cfg(feature = "baryx-3d")]
            {
                use nara_physics3d::{CollisionEvent3d, PhysicsAreaEvent3d, SensorEvent3d};
                result(write_stream(
                    w,
                    &mut vec![],
                    [CollisionEvent3d::Stopped { a, b }].iter(),
                ));
                result(write_stream(
                    w,
                    &mut vec![],
                    [SensorEvent3d::Exited { a, b }].iter(),
                ));
                result(write_stream(
                    w,
                    &mut vec![],
                    [PhysicsAreaEvent3d::Exited { area: a, body: b }].iter(),
                ));
            }
        };
        check(&world, true);
        world.despawn(b);
        check(&world, false);
    }
}
