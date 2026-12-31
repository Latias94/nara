use crate::NetError;
use reelback::wire::{
    ComponentId, ComponentSchema, FieldDesc, FieldKind, SchemaFingerprint, SchemaTable, ViewMask,
};
use reelback_core::{EntityKey, PredictionKey};
use std::{any::TypeId, collections::BTreeMap};

/// Interpolate a scalar shadow without subtracting opposite-sign extrema.
/// The endpoint weights also preserve small values next to very large ones.
pub fn interpolate_scalar(from: f64, to: f64, t: f64) -> Result<f64, NetError> {
    if !from.is_finite() || !to.is_finite() || !(0.0..=1.0).contains(&t) {
        return Err(NetError::QuantizationInvalid(
            "invalid interpolation bounds",
        ));
    }
    Ok((1. - t) * from + t * to)
}

/// Uniform scalar grid with an inclusive upper code. Both endpoints participate
/// in the field fingerprint, even for grids with the same number of steps.
#[derive(Clone, Copy, Debug)]
pub struct ScalarGrid {
    min: f32,
    max: f32,
    steps: u32,
    range_tag: [u8; 16],
}
impl ScalarGrid {
    pub fn new(min: f32, max: f32, steps: u32) -> Result<Self, NetError> {
        if !min.is_finite() || !max.is_finite() || min >= max || steps == 0 {
            return Err(NetError::InvalidConfig("invalid scalar grid"));
        }
        let min = min + 0.;
        let max = max + 0.;
        // Reelback borrows semantic tags for the lifetime of the static schema.
        let range = ((min.to_bits() as u64) << 32) | max.to_bits() as u64;
        let mut range_tag = [0; 16];
        let mut i = 0;
        while i < 16 {
            range_tag[i] = b"0123456789abcdef"[((range >> (60 - i * 4)) & 15) as usize];
            i += 1;
        }
        Ok(Self {
            range_tag,
            min,
            max,
            steps,
        })
    }
    pub fn field(&'static self, name: &'static str) -> FieldDesc {
        FieldDesc::new(
            name,
            FieldKind::BoundedU32 {
                min: 0,
                max: self.steps,
            },
        )
        .with_semantic_tag(std::str::from_utf8(&self.range_tag).expect("hexadecimal grid bounds"))
    }
    pub fn encode(self, value: f32) -> Result<u32, NetError> {
        if !(self.min..=self.max).contains(&value) {
            return Err(NetError::QuantizationInvalid("outside scalar grid"));
        }
        let normalized =
            (f64::from(value) - f64::from(self.min)) / (f64::from(self.max) - f64::from(self.min));
        Ok((normalized * f64::from(self.steps)).round() as u32)
    }
    pub fn decode(self, code: u32) -> Result<f32, NetError> {
        if code > self.steps {
            return Err(NetError::QuantizationInvalid("invalid scalar code"));
        }
        let t = f64::from(code) / f64::from(self.steps);
        Ok(interpolate_scalar(f64::from(self.min), f64::from(self.max), t)? as f32)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntityIdentityRecord {
    pub entity: EntityKey,
    pub spawn_gen: u64,
    pub spawn_key: Option<PredictionKey>,
    pub authority_epoch: u32,
}
impl EntityIdentityRecord {
    pub fn resolve(&self, live: &Self) -> Result<EntityKey, NetError> {
        if self != live {
            return Err(NetError::Malformed("stale entity reference"));
        }
        Ok(self.entity)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Projection {
    pub component: ComponentId,
    pub type_id: TypeId,
    pub fingerprint: SchemaFingerprint,
    pub views: ViewMask,
}
#[derive(Default)]
pub struct NetProjectionRegistry {
    table: SchemaTable,
    mappings: BTreeMap<ComponentId, Projection>,
}
impl NetProjectionRegistry {
    pub fn table(&self) -> &SchemaTable {
        &self.table
    }
    pub fn projection(&self, id: ComponentId) -> Option<&Projection> {
        self.mappings.get(&id)
    }
    pub fn register<T: 'static>(
        &mut self,
        schema: ComponentSchema,
        views: ViewMask,
    ) -> Result<ComponentId, NetError> {
        let id = schema.id();
        let entry = Projection {
            component: id,
            type_id: TypeId::of::<T>(),
            fingerprint: schema.fingerprint(),
            views,
        };
        if views.is_empty() || self.mappings.get(&id).is_some_and(|p| p != &entry) {
            return Err(NetError::InvalidConfig("conflicting projection"));
        }
        self.table
            .register(schema)
            .map_err(|_| NetError::InvalidConfig("invalid schema"))?;
        self.mappings.insert(id, entry);
        Ok(id)
    }
    /// The caller supplies the previous authorization separately from the delivered
    /// mask. Only an explicit authorization change revokes cached values.
    pub fn apply_shadow_for_view<T: Clone + 'static>(
        &self,
        id: ComponentId,
        value: &mut T,
        update: ShadowUpdate<'_>,
        mut merge: impl FnMut(&mut T, usize, FieldChange<'_>) -> Result<(), NetError>,
    ) -> Result<(), NetError> {
        let p = self
            .projection(id)
            .ok_or(NetError::Malformed("unknown projection"))?;
        let ShadowUpdate {
            previous,
            authorized,
            delivered,
            words,
        } = update;
        if TypeId::of::<T>() != p.type_id
            || !p.views.contains(authorized)
            || !authorized.contains(delivered)
        {
            return Err(NetError::Malformed("projection type or view mismatch"));
        }
        let schema = self
            .table
            .get(id)
            .ok_or(NetError::Malformed("unknown schema"))?;
        schema
            .validate_words_for_view(words, delivered)
            .map_err(|_| NetError::Malformed("invalid shadow, request baseline"))?;
        let mut candidate = value.clone();
        for (i, f) in schema.fields().iter().enumerate() {
            if f.view_mask.intersects(delivered) {
                let off = schema
                    .field_word_offset(i)
                    .ok_or(NetError::Malformed("field offset"))?;
                merge(
                    &mut candidate,
                    i,
                    FieldChange::Set(&words[off..off + f.kind.word_count() as usize]),
                )?
            } else if f.view_mask.intersects(previous) && !f.view_mask.intersects(authorized) {
                merge(&mut candidate, i, FieldChange::Clear)?
            }
        }
        *value = candidate;
        Ok(())
    }
}
pub struct ShadowUpdate<'a> {
    pub previous: ViewMask,
    pub authorized: ViewMask,
    pub delivered: ViewMask,
    pub words: &'a [u32],
}
pub enum FieldChange<'a> {
    Set(&'a [u32]),
    Clear,
}
/// Field zero of an ECS shadow. Absent payload words must be zero so a
/// removal cannot retain hidden data from the previous revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentPresence<'a> {
    Removed,
    Present(&'a [u32]),
}
impl<'a> ComponentPresence<'a> {
    // Reserve one Boolean in the 64-field schema. Other fields use at most two words each.
    const MAX_PAYLOAD_WORDS: usize = (reelback::wire::schema::MAX_FIELDS_PER_SCHEMA - 1) * 2;
    pub fn encode(&self, width: usize) -> Result<Vec<u32>, NetError> {
        if width > Self::MAX_PAYLOAD_WORDS {
            return Err(NetError::Malformed("invalid presence width"));
        }
        let count = width + 1;
        match self {
            Self::Removed => Ok(vec![0; count]),
            Self::Present(w) if w.len() == width => {
                Ok(std::iter::once(1).chain(w.iter().copied()).collect())
            }
            _ => Err(NetError::Malformed("invalid presence width")),
        }
    }
    pub fn decode(words: &'a [u32], width: usize) -> Result<Self, NetError> {
        if width > Self::MAX_PAYLOAD_WORDS {
            return Err(NetError::Malformed("invalid presence width"));
        }
        match words {
            [0, w @ ..] if w.len() == width && w.iter().all(|&v| v == 0) => Ok(Self::Removed),
            [1, w @ ..] if w.len() == width => Ok(Self::Present(w)),
            _ => Err(NetError::Malformed("invalid presence")),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InternedId(pub u32);
pub struct InternedStringTable {
    strings: Vec<String>,
    remaining: usize,
    max_entries: u32,
}
impl InternedStringTable {
    pub fn new(max_entries: u32, max_bytes: usize) -> Self {
        Self {
            strings: vec![],
            remaining: max_bytes,
            max_entries,
        }
    }
    /// Query a negotiated dictionary without extending it after admission.
    pub fn lookup(&self, s: &str) -> Option<InternedId> {
        self.strings
            .iter()
            .position(|v| v == s)
            .map(|i| InternedId(i as u32))
    }
    pub fn intern(&mut self, s: &str) -> Result<InternedId, NetError> {
        if let Some(id) = self.lookup(s) {
            return Ok(id);
        }
        if self.strings.len() >= self.max_entries as usize || s.len() > self.remaining {
            return Err(NetError::Malformed("dictionary budget"));
        }
        let id = InternedId(self.strings.len() as u32);
        self.strings.push(s.to_owned());
        self.remaining -= s.len();
        Ok(id)
    }
    pub fn resolve(&self, id: InternedId) -> Result<&str, NetError> {
        self.strings
            .get(id.0 as usize)
            .map(String::as_str)
            .ok_or(NetError::Malformed("unknown bulk string"))
    }
    pub fn digest(&self) -> [u8; 32] {
        let mut h = blake3::Hasher::new();
        for s in &self.strings {
            h.update(&(s.len() as u64).to_le_bytes());
            h.update(s.as_bytes());
        }
        *h.finalize().as_bytes()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn view_changes_are_atomic() {
        const K: FieldKind = FieldKind::BoundedU32 { min: 0, max: 100 };
        static F: [FieldDesc; 2] = [
            FieldDesc::new("hp", K).with_view(ViewMask::PUBLIC),
            FieldDesc::new("ammo", K).with_view(ViewMask::OWNER),
        ];
        let s = ComponentSchema::new("Actor", 1, &F).unwrap();
        let mut reg = NetProjectionRegistry::default();
        let id = reg.register::<[u32; 2]>(s, ViewMask::ALL).unwrap();
        assert!(reg.register::<u32>(s, ViewMask::ALL).is_err());
        let mut v = [100u32, 30];
        let apply = |v: &mut [u32; 2], a, d| {
            reg.apply_shadow_for_view(
                id,
                v,
                ShadowUpdate {
                    previous: ViewMask::ALL,
                    authorized: a,
                    delivered: d,
                    words: &[98, 77],
                },
                |v, i, c| {
                    v[i] = match c {
                        FieldChange::Clear => 0,
                        FieldChange::Set(w) => w[0],
                    };
                    if v[i] == 77 {
                        return Err(NetError::Malformed("rejected"));
                    }
                    Ok(())
                },
            )
        };
        assert!(apply(&mut v, ViewMask::ALL, ViewMask::ALL).is_err());
        assert_eq!(v, [100, 30]);
        apply(&mut v, ViewMask::ALL, ViewMask::PUBLIC).unwrap();
        assert_eq!(v, [98, 30]);
        apply(&mut v, ViewMask::PUBLIC, ViewMask::PUBLIC).unwrap();
        assert_eq!(v, [98, 0]);
    }
}
#[test]
fn bounded_dictionary_and_identity() {
    let mut table = InternedStringTable::new(2, 6);
    let id = table.intern("health").unwrap();
    let digest = table.digest();
    assert_eq!(table.resolve(id).unwrap(), "health");
    assert!(table.intern("other").is_err());
    assert_eq!(table.digest(), digest);
    let old = EntityIdentityRecord {
        entity: EntityKey::try_from_raw(5, 1).unwrap(),
        spawn_gen: 3,
        authority_epoch: 1,
        spawn_key: None,
    };
    let new = EntityIdentityRecord {
        entity: EntityKey::try_from_raw(5, 2).unwrap(),
        ..old
    };
    assert!(old.resolve(&new).is_err());
    for v in [ComponentPresence::Removed, ComponentPresence::Present(&[0])] {
        assert_eq!(
            ComponentPresence::decode(&v.encode(1).unwrap(), 1).unwrap(),
            v
        )
    }
    assert!(ComponentPresence::decode(&[0, 1], 1).is_err());
    assert!(ComponentPresence::decode(&[0], 1).is_err());
}
