//! NGPS v1. Struct field order below is wire order. Maps and sets are strictly ascending,
//! queues and the pending branch preserve order. Only explicit grants and base attributes
//! travel on the wire. Derived tables are rebuilt against the bound immutable catalog.
use super::validation::{rebuild, validate};
use crate::*;
use nara_core::wire::{BoundedByteWriter, ByteReader, WireError};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    num::NonZeroU32,
};

const MAGIC: &[u8; 4] = b"NGPS";
const VERSION: u16 = 1;
const LIMIT: GameplayLimits = GameplayLimits::MAX;

type ResultWire<T> = Result<T, GameplayError>;

// Counting uses the exact same field walk as export, without allocating a wire copy for
// native checkpoints. Byte and record budgets include nested records and branch payloads.
struct Encoder<'a> {
    bytes: Option<&'a mut BoundedByteWriter>,
    remaining_bytes: usize,
    remaining_records: usize,
}
struct Decoder<'a> {
    bytes: ByteReader<'a>,
    remaining: usize,
}
impl Encoder<'_> {
    fn put(&mut self, data: &[u8]) -> ResultWire<()> {
        self.remaining_bytes =
            self.remaining_bytes
                .checked_sub(data.len())
                .ok_or(GameplayError::LimitExceeded {
                    budget: "NGPS bytes",
                    limit: LIMIT.max_cooked_bytes,
                    actual: (LIMIT.max_cooked_bytes - self.remaining_bytes)
                        .saturating_add(data.len()),
                })?;
        if let Some(bytes) = &mut self.bytes {
            bytes.put_bytes(data).map_err(wire_error)?;
        }
        Ok(())
    }
    fn count(&mut self, count: usize) -> ResultWire<()> {
        self.remaining_records =
            self.remaining_records
                .checked_sub(count)
                .ok_or(GameplayError::LimitExceeded {
                    budget: "NGPS records",
                    limit: LIMIT.max_records,
                    actual: (LIMIT.max_records - self.remaining_records).saturating_add(count),
                })?;
        self.length(count)
    }
    fn length(&mut self, n: usize) -> ResultWire<()> {
        u32::try_from(n)
            .map_err(|_| GameplayError::Overflow)?
            .write(self)
    }
}
impl Decoder<'_> {
    fn count(&mut self, limit: usize) -> ResultWire<usize> {
        let n = self
            .bytes
            .checked_count(self.remaining.min(limit), 1)
            .map_err(wire_error)?;
        self.remaining -= n;
        Ok(n)
    }
}
fn wire_error(error: WireError) -> GameplayError {
    match error {
        WireError::UnsupportedVersion(version) => GameplayError::UnsupportedVersion {
            format: "NGPS",
            version: version.into(),
        },
        WireError::LimitExceeded { limit, actual } => GameplayError::LimitExceeded {
            budget: "NGPS",
            limit,
            actual,
        },
        other => GameplayError::Codec(other.to_string()),
    }
}

pub fn simulation_digest(
    state: &GameplayState,
    catalog: &GameplayCatalogAsset,
) -> Result<[u8; 32], GameplayError> {
    Ok(*blake3::hash(&simulation_bytes(state, catalog)?).as_bytes())
}
/// Encode the authoritative fields only. Host delivery lag is local to a branch.
pub(super) fn simulation_bytes(
    state: &GameplayState,
    catalog: &GameplayCatalogAsset,
) -> ResultWire<Vec<u8>> {
    validate(state, catalog)?;
    let mut bytes = BoundedByteWriter::new(LIMIT.max_cooked_bytes);
    state.write_simulation(&mut Encoder::new(Some(&mut bytes)))?;
    Ok(bytes.into_bytes())
}

/// Durable NGPS v1 includes the complete pending branch.
pub fn export_portable(
    state: &GameplayState,
    catalog: &GameplayCatalogAsset,
) -> Result<Vec<u8>, GameplayError> {
    validate(state, catalog)?;
    let mut bytes = BoundedByteWriter::new(LIMIT.max_cooked_bytes);
    let mut out = Encoder::new(Some(&mut bytes));
    out.encode(state)?;
    Ok(bytes.into_bytes())
}
impl<'a> Encoder<'a> {
    fn new(bytes: Option<&'a mut BoundedByteWriter>) -> Self {
        Self {
            bytes,
            remaining_bytes: LIMIT.max_cooked_bytes,
            remaining_records: LIMIT.max_records,
        }
    }
    fn encode(&mut self, state: &GameplayState) -> ResultWire<()> {
        self.put(MAGIC)?;
        VERSION.write(self)?;
        0u16.write(self)?;
        0u32.write(self)?;
        state.write_simulation(self)?;
        state.pending_settled_effects.write(self)
    }
}
pub(crate) fn check_limits(state: &GameplayState) -> ResultWire<()> {
    Encoder::new(None).encode(state)
}

pub fn import_portable(
    bytes: &[u8],
    catalog: &GameplayCatalogAsset,
) -> Result<GameplayState, GameplayError> {
    let mut input = Decoder {
        bytes: ByteReader::bounded(bytes, LIMIT.max_cooked_bytes).map_err(wire_error)?,
        remaining: LIMIT.max_records,
    };
    input
        .bytes
        .expect_header(MAGIC, VERSION)
        .map_err(wire_error)?;
    if input.bytes.u16().map_err(wire_error)? != 0 || input.bytes.u32().map_err(wire_error)? != 0 {
        return Err(GameplayError::InvalidWire {
            section: "NGPS",
            offset: 6,
            reason: "nonzero flags or reserved field",
        });
    }
    let binding = ContentBinding::read(&mut input)?;
    check_binding(&binding, catalog)?;
    let mut state = GameplayState::read_body(binding, &mut input)?;
    input.bytes.finish().map_err(wire_error)?;
    rebuild(&mut state, catalog)?;
    Ok(state)
}

trait Wire: Sized {
    fn write(&self, out: &mut Encoder) -> ResultWire<()>;
    fn read(input: &mut Decoder<'_>) -> ResultWire<Self>;
}
macro_rules! scalar {
    ($ty:ident) => {
        impl Wire for $ty {
            fn write(&self, out: &mut Encoder) -> ResultWire<()> {
                out.put(&self.to_le_bytes())
            }
            fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
                input.bytes.$ty().map_err(wire_error)
            }
        }
    };
}
scalar!(u8);
scalar!(u16);
scalar!(u32);
scalar!(u64);
scalar!(i64);
impl Wire for bool {
    fn write(&self, out: &mut Encoder) -> ResultWire<()> {
        u8::from(*self).write(out)
    }
    fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
        input.bytes.bool().map_err(wire_error)
    }
}
impl Wire for String {
    fn write(&self, out: &mut Encoder) -> ResultWire<()> {
        if self.is_empty() {
            return Err(GameplayError::InvalidState);
        }
        bound("NGPS ID", self.len(), LIMIT.max_id_bytes)?;
        out.length(self.len())?;
        out.put(self.as_bytes())
    }
    fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
        let text = input
            .bytes
            .str_u32(LIMIT.max_id_bytes)
            .map_err(wire_error)?;
        if text.is_empty() {
            return Err(GameplayError::InvalidState);
        }
        Ok(text.into())
    }
}
macro_rules! wrapped {
    ($($ty:ident),*) => {$(
        impl Wire for $ty {
            fn write(&self, out: &mut Encoder) -> ResultWire<()> {
                self.0.write(out)
            }
            fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
                Ok(Self(Wire::read(input)?))
            }
        }
    )*};
}
wrapped!(
    CatalogId,
    AttributeId,
    AbilityId,
    WindowId,
    EffectId,
    ActionId,
    InteractableTemplateId,
    SettledEffectId,
    TagId,
    HitGroupId,
    EffectInstanceId,
    InputToken,
    TickSpan,
    ActionTick,
    ActorTick,
    SimTick
);
impl Wire for GameplayValue {
    fn write(&self, out: &mut Encoder) -> ResultWire<()> {
        self.raw().write(out)
    }
    fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
        Ok(Self::from_raw(i64::read(input)?))
    }
}
impl Wire for InputSeatId {
    fn write(&self, out: &mut Encoder) -> ResultWire<()> {
        self.get().write(out)
    }
    fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
        Ok(Self::new(u32::read(input)?))
    }
}
impl Wire for NonZeroU32 {
    fn write(&self, out: &mut Encoder) -> ResultWire<()> {
        self.get().write(out)
    }
    fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
        Self::new(u32::read(input)?).ok_or(GameplayError::InvalidState)
    }
}
impl Wire for EntityUuid {
    fn write(&self, out: &mut Encoder) -> ResultWire<()> {
        out.put(self.as_uuid().as_bytes())
    }
    fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
        Self::try_from_bytes(input.bytes.array().map_err(wire_error)?)
            .map_err(|_| GameplayError::InvalidState)
    }
}
impl Wire for CatalogDigest {
    fn write(&self, out: &mut Encoder) -> ResultWire<()> {
        out.put(&self.0)
    }
    fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
        Ok(Self(input.bytes.array().map_err(wire_error)?))
    }
}
impl<T: Wire> Wire for Option<T> {
    fn write(&self, out: &mut Encoder) -> ResultWire<()> {
        self.is_some().write(out)?;
        if let Some(value) = self {
            value.write(out)?;
        }
        Ok(())
    }
    fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
        bool::read(input)?.then(|| T::read(input)).transpose()
    }
}
impl<A: Wire, B: Wire> Wire for (A, B) {
    fn write(&self, out: &mut Encoder) -> ResultWire<()> {
        self.0.write(out)?;
        self.1.write(out)
    }
    fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
        Ok((A::read(input)?, B::read(input)?))
    }
}
impl<K: Wire + Ord, V: Wire> Wire for BTreeMap<K, V> {
    fn write(&self, out: &mut Encoder) -> ResultWire<()> {
        out.count(self.len())?;
        for (key, value) in self {
            key.write(out)?;
            value.write(out)?;
        }
        Ok(())
    }
    fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
        let mut map = Self::new();
        for _ in 0..input.count(LIMIT.max_records)? {
            let key = K::read(input)?;
            if map.last_key_value().is_some_and(|(last, _)| last >= &key) {
                return Err(GameplayError::InvalidState);
            }
            map.insert(key, V::read(input)?);
        }
        Ok(map)
    }
}
impl<T: Wire + Ord> Wire for BTreeSet<T> {
    fn write(&self, out: &mut Encoder) -> ResultWire<()> {
        out.count(self.len())?;
        for value in self {
            value.write(out)?;
        }
        Ok(())
    }
    fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
        let mut set = Self::new();
        for _ in 0..input.count(LIMIT.max_records)? {
            let value = T::read(input)?;
            if set.last().is_some_and(|last| last >= &value) {
                return Err(GameplayError::InvalidState);
            }
            set.insert(value);
        }
        Ok(set)
    }
}
impl Wire for Vec<u8> {
    fn write(&self, out: &mut Encoder) -> ResultWire<()> {
        out.length(self.len())?;
        out.put(self)
    }
    fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
        Ok(input
            .bytes
            .bytes_u32(LIMIT.max_cooked_bytes)
            .map_err(wire_error)?
            .to_vec())
    }
}
macro_rules! ordered {
    ($ty:ty,$limit:expr) => {
        impl Wire for $ty {
            fn write(&self, out: &mut Encoder) -> ResultWire<()> {
                out.count(self.len())?;
                for value in self {
                    value.write(out)?;
                }
                Ok(())
            }
            fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
                (0..input.count($limit)?)
                    .map(|_| Wire::read(input))
                    .collect()
            }
        }
    };
}
ordered!(VecDeque<BufferedIntent>, LIMIT.max_buffer_per_seat);
ordered!(Vec<PendingSettledEffect>, LIMIT.max_records);

impl Wire for GameplayEntityKey {
    fn write(&self, out: &mut Encoder) -> ResultWire<()> {
        match self {
            Self::Authored(id) => {
                0u8.write(out)?;
                id.write(out)
            }
            Self::Spawned {
                spawner,
                serial,
                generation,
            } => {
                1u8.write(out)?;
                spawner.write(out)?;
                serial.write(out)?;
                generation.write(out)
            }
        }
    }
    fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
        match u8::read(input)? {
            0 => Ok(Self::Authored(Wire::read(input)?)),
            1 => Ok(Self::Spawned {
                spawner: Wire::read(input)?,
                serial: Wire::read(input)?,
                generation: Wire::read(input)?,
            }),
            _ => Err(GameplayError::InvalidState),
        }
    }
}
impl Wire for TagSource {
    fn write(&self, out: &mut Encoder) -> ResultWire<()> {
        match self {
            Self::Actor(v) => {
                0u8.write(out)?;
                v.write(out)
            }
            Self::Effect(v) => {
                1u8.write(out)?;
                v.write(out)
            }
            Self::Ability(v) => {
                2u8.write(out)?;
                v.write(out)
            }
            Self::External(v) => {
                3u8.write(out)?;
                v.write(out)
            }
        }
    }
    fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
        match u8::read(input)? {
            0 => Ok(Self::Actor(Wire::read(input)?)),
            1 => Ok(Self::Effect(Wire::read(input)?)),
            2 => Ok(Self::Ability(Wire::read(input)?)),
            3 => Ok(Self::External(Wire::read(input)?)),
            _ => Err(GameplayError::InvalidState),
        }
    }
}
macro_rules! variants {
    ($ty:ty, $($tag:literal => $variant:ident),+) => {
        impl Wire for $ty {
            fn write(&self, out: &mut Encoder) -> ResultWire<()> {
                let tag: u8 = match self { $(Self::$variant => $tag),+ };
                tag.write(out)
            }
            fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
                match u8::read(input)? {
                    $($tag => Ok(Self::$variant),)+
                    _ => Err(GameplayError::InvalidState),
                }
            }
        }
    };
}
variants!(EffectClock, 0 => GlobalSim, 1 => TargetActorLocal);
variants!(GameplayInputPhase, 0 => Started, 1 => Changed, 2 => Released);

// Exhaustive construction makes additions to frozen records require an explicit wire decision.
macro_rules! record {
    ($ty:ty, $($field:ident),+ $(; cache $($cache:ident),+)?) => {
        impl Wire for $ty {
            fn write(&self, out: &mut Encoder) -> ResultWire<()> {
                $(self.$field.write(out)?;)+
                Ok(())
            }
            fn read(input: &mut Decoder<'_>) -> ResultWire<Self> {
                Ok(Self {
                    $($field: Wire::read(input)?,)+
                    $($($cache: Default::default(),)+)?
                })
            }
        }
    };
}
record!(ContentBinding, catalog_id, rules_version, catalog_digest);
record!(ActorKey, entity, incarnation);
variants!(AttackSource, 0 => Local, 1 => External);
record!(AttackId, source, actor, activation_serial);
record!(HitKey, attack, group, pulse, target);
record!(ActorClock, tick, remaining, pending_freeze);
record!(GameplayTagContainer, grants; cache inherited_counts);
record!(AttributeSet, base; cache current, aggregator);
record!(
    ActiveGameplayEffect,
    instance_id,
    effect_id,
    source,
    target,
    stacks,
    clock,
    start_tick,
    expires_at,
    next_period_tick
);
record!(ActiveWindows, ids; cache order, catalog_ranks);
record!(ActiveAttack, id, ability_id, cursor, active_windows);
record!(
    CombatState,
    active_attack,
    activation_serial,
    retired_external_through,
    consumed_hits,
    cooldowns,
    stagger_remaining,
    invuln,
    super_armor
);
record!(CoyoteState, grounded, last_grounded, consumed);
record!(
    GameplayActor,
    key,
    revision,
    clock,
    tags,
    attributes,
    effects,
    combat,
    coyote
);
record!(
    BufferedIntent,
    actor,
    token,
    action_id,
    phase,
    value,
    expires_at
);
record!(GameplayInputBuffer, next_token, seats, seat_bindings, held);
record!(InteractionKey, target, actor);
record!(InsideInteraction, template, entered, next_trigger);
record!(
    InteractionHold,
    seat,
    actor,
    target,
    template_id,
    action_id,
    held_ticks
);
record!(
    InteractionState,
    previous_inside,
    holds,
    release_latches,
    cooldowns,
    consumed_one_shots
);
record!(
    PendingSettledEffect,
    sim_tick,
    actor,
    ordinal,
    effect_id,
    payload
);

impl GameplayState {
    fn write_simulation(&self, out: &mut Encoder) -> ResultWire<()> {
        self.binding.write(out)?;
        self.sim_tick.write(out)?;
        self.revision.write(out)?;
        self.actors.write(out)?;
        self.next_effect_instance.write(out)?;
        self.input.write(out)?;
        self.interactions.write(out)
    }
    fn read_body(binding: ContentBinding, input: &mut Decoder<'_>) -> ResultWire<Self> {
        Ok(Self {
            binding,
            sim_tick: Wire::read(input)?,
            revision: Wire::read(input)?,
            actors: Wire::read(input)?,
            next_effect_instance: Wire::read(input)?,
            input: Wire::read(input)?,
            interactions: Wire::read(input)?,
            pending_settled_effects: Wire::read(input)?,
        })
    }
}

#[cfg(test)]
mod tests;
