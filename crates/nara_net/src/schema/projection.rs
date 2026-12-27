use crate::NetError;
use reelback::wire::{
    ComponentId, ComponentSchema, SchemaFingerprint, SchemaTable, ViewMask,
    validate_component_words_for_view,
};
use reelback_core::{EntityKey, SpawnKey};
use std::{any::TypeId, collections::BTreeMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntityIdentityRecord {
    pub entity: EntityKey,
    pub spawn_gen: u64,
    pub spawn_key: Option<SpawnKey>,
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
        if !views.is_valid()
            || views == ViewMask::NONE
            || self.mappings.get(&id).is_some_and(|p| p != &entry)
        {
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
            || !previous.is_valid()
            || authorized.0 & !p.views.0 != 0
            || delivered.0 & !authorized.0 != 0
        {
            return Err(NetError::Malformed("projection type or view mismatch"));
        }
        let schema = self
            .table
            .get(id)
            .ok_or(NetError::Malformed("unknown schema"))?;
        validate_component_words_for_view(schema, words, delivered)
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentPresence {
    Removed,
    Present(Vec<u32>),
}
impl ComponentPresence {
    pub fn encode(&self) -> Vec<u32> {
        match self {
            Self::Removed => vec![0],
            Self::Present(w) => std::iter::once(1).chain(w.iter().copied()).collect(),
        }
    }
    pub fn decode(words: &[u32], width: usize) -> Result<Self, NetError> {
        match words {
            [0] => Ok(Self::Removed),
            [1, w @ ..] if w.len() == width => Ok(Self::Present(w.to_vec())),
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
    pub fn intern(&mut self, s: &str) -> Result<InternedId, NetError> {
        if let Some(i) = self.strings.iter().position(|v| v == s) {
            return Ok(InternedId(i as u32));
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
    use reelback::wire::{FieldDesc, FieldKind};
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
    for v in [
        ComponentPresence::Removed,
        ComponentPresence::Present(vec![0]),
    ] {
        assert_eq!(ComponentPresence::decode(&v.encode(), 1).unwrap(), v)
    }
}
