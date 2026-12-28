use crate::*;
use nara_core::wire::{BoundedByteWriter as Writer, ByteReader, WireError};
use std::num::NonZeroU32;

type Result<T> = std::result::Result<T, GameplayError>;
const LIMITS: GameplayLimits = GameplayLimits::MAX;

impl From<WireError> for GameplayError {
    fn from(error: WireError) -> Self {
        match error {
            WireError::UnsupportedVersion(version) => Self::UnsupportedVersion {
                format: "NGLY",
                version: version.into(),
            },
            WireError::LimitExceeded { limit, actual } => Self::LimitExceeded {
                budget: "NGLY",
                limit,
                actual,
            },
            other => Self::Codec(other.to_string()),
        }
    }
}

pub(super) struct Decoder<'a> {
    pub reader: ByteReader<'a>,
    pub size: usize,
    pub remaining: usize,
}

impl Decoder<'_> {
    pub fn invalid(&self, reason: &'static str) -> GameplayError {
        GameplayError::InvalidWire {
            section: "NGLY",
            offset: self.size - self.reader.remaining(),
            reason,
        }
    }

    fn list<T>(&mut self, limit: usize) -> Result<(usize, Vec<T>)> {
        let count = self.reader.checked_count(limit.min(self.remaining), 1)?;
        self.remaining -= count;
        Ok((count, self.reader.reserve_vec(count, limit, 1)?))
    }
}

pub(super) trait Wire: Sized {
    fn write(&self, out: &mut Writer) -> Result<()>;
    fn read(input: &mut Decoder<'_>) -> Result<Self>;
}

macro_rules! scalar {
    ($ty:ty, $put:ident, $get:ident) => {
        impl Wire for $ty {
            fn write(&self, out: &mut Writer) -> Result<()> {
                Ok(out.$put(*self)?)
            }
            fn read(input: &mut Decoder<'_>) -> Result<Self> {
                Ok(input.reader.$get()?)
            }
        }
    };
}
scalar!(u16, put_u16, u16);
scalar!(u32, put_u32, u32);
scalar!(i32, put_i32, i32);
scalar!(bool, put_bool, bool);

impl Wire for i16 {
    fn write(&self, out: &mut Writer) -> Result<()> {
        Ok(out.put_bytes(&self.to_le_bytes())?)
    }
    fn read(input: &mut Decoder<'_>) -> Result<Self> {
        Ok(input.reader.i16()?)
    }
}
impl Wire for NonZeroU32 {
    fn write(&self, out: &mut Writer) -> Result<()> {
        self.get().write(out)
    }
    fn read(input: &mut Decoder<'_>) -> Result<Self> {
        Self::new(input.reader.u32()?).ok_or_else(|| input.invalid("expected nonzero u32"))
    }
}
impl Wire for SpatialUnits {
    fn write(&self, out: &mut Writer) -> Result<()> {
        self.raw().write(out)
    }
    fn read(input: &mut Decoder<'_>) -> Result<Self> {
        Self::new(input.reader.i32()?)
    }
}
impl Wire for GameplayValue {
    fn write(&self, out: &mut Writer) -> Result<()> {
        Ok(out.put_i64(self.raw())?)
    }
    fn read(input: &mut Decoder<'_>) -> Result<Self> {
        Ok(Self::from_raw(input.reader.i64()?))
    }
}
impl Wire for String {
    fn write(&self, out: &mut Writer) -> Result<()> {
        Ok(out.put_str_u32(self, LIMITS.max_id_bytes)?)
    }
    fn read(input: &mut Decoder<'_>) -> Result<Self> {
        Ok(input.reader.str_u32(LIMITS.max_id_bytes)?.to_owned())
    }
}
impl<T: Wire> Wire for Option<T> {
    fn write(&self, out: &mut Writer) -> Result<()> {
        out.put_bool(self.is_some())?;
        if let Some(value) = self {
            value.write(out)?;
        }
        Ok(())
    }
    fn read(input: &mut Decoder<'_>) -> Result<Self> {
        input.reader.bool()?.then(|| T::read(input)).transpose()
    }
}
impl<T: Wire> Wire for Vec<T> {
    fn write(&self, out: &mut Writer) -> Result<()> {
        out.put_len_u32(self.len())?;
        for item in self {
            item.write(out)?;
        }
        Ok(())
    }
    fn read(input: &mut Decoder<'_>) -> Result<Self> {
        let (count, mut items) = input.list(LIMITS.max_records)?;
        for _ in 0..count {
            items.push(T::read(input)?);
        }
        Ok(items)
    }
}

// Queries use preorder. Reserve all siblings against both budgets before descending.
impl Wire for TagQuery {
    fn write(&self, out: &mut Writer) -> Result<()> {
        let mut pending = vec![self];
        while let Some(node) = pending.pop() {
            let tag = match node {
                Self::Has(_) => 0,
                Self::Exact(_) => 1,
                Self::All(_) => 2,
                Self::Any(_) => 3,
                Self::None(_) => 4,
            };
            out.put_u8(tag)?;
            match node {
                Self::Has(id) | Self::Exact(id) => id.write(out)?,
                Self::All(v) | Self::Any(v) | Self::None(v) => {
                    out.put_len_u32(v.len())?;
                    pending.extend(v.iter().rev());
                }
            }
        }
        Ok(())
    }
    fn read(input: &mut Decoder<'_>) -> Result<Self> {
        input.remaining = input
            .remaining
            .checked_sub(1)
            .ok_or_else(|| input.invalid("query exceeds record limit"))?;
        let mut left = LIMITS.max_query_nodes - 1;
        let mut stack = Vec::new();
        loop {
            let mut query = match input.reader.u8()? {
                0 => Self::Has(TagId::read(input)?),
                1 => Self::Exact(TagId::read(input)?),
                op @ 2..=4 => {
                    let (count, children) = input.list(left)?;
                    left -= count;
                    let build: fn(Vec<Self>) -> Self = match op {
                        2 => Self::All,
                        3 => Self::Any,
                        _ => Self::None,
                    };
                    if count > 0 {
                        stack.push((build, count, children));
                        continue;
                    }
                    build(children)
                }
                _ => return Err(input.invalid("unknown query operator")),
            };
            loop {
                let Some((build, count, mut children)) = stack.pop() else {
                    return Ok(query);
                };
                children.push(query);
                if children.len() < count {
                    stack.push((build, count, children));
                    break;
                }
                query = build(children);
            }
        }
    }
}

// Keep the two directions in one field list. Exhaustive patterns catch schema drift.
macro_rules! wrappers {
    ($($ty:ident),*) => {$(
        impl Wire for $ty {
            fn write(&self, out: &mut Writer) -> Result<()> { self.0.write(out) }
            fn read(input: &mut Decoder<'_>) -> Result<Self> { Ok(Self(Wire::read(input)?)) }
        }
    )*};
}
wrappers!(
    TagId,
    ActionTick,
    TickSpan,
    NonZeroTickSpan,
    CollisionMask,
    HitGroupId,
    CatalogId,
    AttributeId,
    AbilityId,
    EffectId,
    ActionId,
    CueId,
    WindowId,
    InteractableTemplateId,
    PromptKey,
    SettledEffectId
);

macro_rules! record {
    ($ty:ident { $($field:ident),+ }) => {
        impl Wire for $ty {
            fn write(&self, out: &mut Writer) -> Result<()> {
                let Self { $($field),+ } = self;
                $($field.write(out)?;)+
                Ok(())
            }
            fn read(input: &mut Decoder<'_>) -> Result<Self> {
                Ok(Self { $($field: Wire::read(input)?),+ })
            }
        }
    };
}
record!(GameplayCatalogSpec {
    catalog_id,
    rules_version,
    tags,
    attributes,
    effects,
    abilities,
    interactables
});
record!(GameplayTagSpec {
    id,
    path,
    parent,
    subtree_end_exclusive
});
record!(AttributeSpec {
    id,
    min,
    default_base,
    max
});
record!(AttributeModifier {
    attribute_id,
    op,
    value,
    priority
});
record!(AttributeDelta {
    attribute_id,
    amount
});
record!(GameplayEffectSpec {
    id,
    duration,
    clock,
    period,
    scope,
    stacking,
    requires,
    grants,
    modifiers,
    on_apply,
    periodic,
    on_expire
});
record!(Position2 { x, y });
record!(Position3 { x, y, z });
record!(DamageSpec {
    attribute_id,
    amount,
    stagger,
    attacker_hitstop,
    target_hitstop,
    effects
});
record!(HitboxSpec {
    shape,
    mask,
    group,
    pulse_interval,
    damage
});
record!(HurtboxSpec { shape, mask });
record!(ActionWindow {
    id,
    start,
    end,
    ordinal,
    kind
});
record!(PointEvent {
    tick,
    ordinal,
    kind
});
record!(ComboTransition {
    action_id,
    target,
    start,
    end,
    priority,
    requires
});
record!(AbilitySpec {
    id,
    action_id,
    duration,
    cooldown,
    requires,
    costs,
    windows,
    events,
    combos
});
record!(InteractableSpec {
    id,
    volume,
    boundary,
    mode,
    action_id,
    prompt_key,
    required_ticks,
    minimum_facing_q15,
    priority,
    requires,
    cooldown,
    cooldown_scope,
    one_shot,
    effects
});

macro_rules! variants {
    ($ty:ident { $($tag:literal => $variant:ident $(($item:ident))? $({$($field:ident),+})?),+ }) => {
        impl Wire for $ty {
            fn write(&self, out: &mut Writer) -> Result<()> {
                match self {
                    $(Self::$variant $(($item))? $({$($field),+})? => {
                        out.put_u8($tag)?;
                        $($item.write(out)?;)?
                        $($($field.write(out)?;)+)?
                    })+
                }
                Ok(())
            }
            fn read(input: &mut Decoder<'_>) -> Result<Self> {
                Ok(match input.reader.u8()? {
                    $($tag => Self::$variant $(({let $item = Wire::read(input)?; $item}))? $({$($field: Wire::read(input)?),+})?,)+
                    _ => return Err(input.invalid(concat!("unknown ", stringify!($ty)))),
                })
            }
        }
    };
}
variants!(ModifierOp { 0 => Add, 1 => Multiply, 2 => Override, 3 => Min, 4 => Max });
variants!(EffectDuration { 0 => Instant, 1 => Finite(ticks), 2 => Infinite });
variants!(EffectClock { 0 => GlobalSim, 1 => TargetActorLocal });
variants!(StackScope { 0 => ByTarget, 1 => BySource });
variants!(StackingPolicy { 0 => Independent, 1 => RefreshDuration, 2 => Stack { max, refresh_duration }, 3 => ReplaceStrongest { group, strength }, 4 => RejectDuplicate });
variants!(HitShape { 0 => TwoD(shape), 1 => ThreeD(shape) });
variants!(HitShape2d { 0 => Circle { center, radius }, 1 => Aabb { min, max } });
variants!(HitShape3d { 0 => Sphere { center, radius }, 1 => Aabb { min, max } });
variants!(WindowKind { 0 => Hitbox(hit), 1 => Hurtbox(hurt), 2 => Invuln, 3 => SuperArmor, 4 => Cancel { abilities } });
variants!(PointEventKind { 0 => ApplyEffect(effect), 1 => Present(cue), 2 => Settle(effect) });
variants!(BoundaryPolicy { 0 => Inclusive, 1 => Exclusive });
variants!(InteractionMode { 0 => Press, 1 => Hold, 2 => OnEnter, 3 => OnExit, 4 => WhileInside { interval } });
variants!(CooldownScope { 0 => PerActor, 1 => Shared });
