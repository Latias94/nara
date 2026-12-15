use std::{any::TypeId, collections::BTreeMap};

use nara_reflect::{ComponentValue, Schema, TypeSchema};

use crate::{
    NET_PROTOCOL_DOMAIN, NetComponentId, NetDecodeLimits, NetError, NetHandshake, NetSessionId,
    codec::normalize_f32, protocol::cap,
};

use super::NetComponentPayload;

#[derive(Default)]
pub struct ReplicationRegistry {
    entries: BTreeMap<NetComponentId, Entry>,
}

pub(super) struct Entry {
    schema: TypeSchema,
    ty: TypeId,
    canonicalize: fn(&TypeSchema, &[u8]) -> Result<Vec<u8>, NetError>,
    #[cfg(feature = "ecs")]
    pub ecs: Option<super::ecs::ComponentOps>,
}

impl ReplicationRegistry {
    pub fn register<T: Schema>(&mut self) -> Result<NetComponentId, NetError> {
        let id = component_id(T::COMPONENT_ID);
        if let Some(existing) = self.entries.get(&id) {
            if existing.ty != TypeId::of::<T>() {
                return Err(NetError::ComponentIdConflict(T::COMPONENT_ID));
            }
            return Ok(id);
        }
        let schema = T::type_schema()?;
        if !schema.supports_postcard()
            || schema.id().as_str() != T::COMPONENT_ID
            || schema.version().0 != 1
        {
            return Err(NetError::InvalidConfig(
                "registered components require a matching native Postcard v1 Schema",
            ));
        }
        self.entries.insert(
            id,
            Entry {
                schema,
                ty: TypeId::of::<T>(),
                canonicalize: |schema, bytes| encode_value(schema, &T::decode_postcard(bytes)?),
                #[cfg(feature = "ecs")]
                ecs: None,
            },
        );
        Ok(id)
    }

    /// Hashes the full wire contract in component ID order, independent of registration order.
    pub fn registry_hash(&self) -> [u8; 32] {
        let mut hash = blake3::Hasher::new_derive_key(NET_PROTOCOL_DOMAIN);
        hash.update(b"registry");
        hash.update(&(self.entries.len() as u64).to_le_bytes());
        for (id, entry) in &self.entries {
            hash.update(&id.0.to_le_bytes());
            let name = entry.schema.id().as_str().as_bytes();
            hash.update(&(name.len() as u64).to_le_bytes());
            hash.update(name);
            hash.update(entry.schema.postcard_schema_hash().as_bytes());
        }
        *hash.finalize().as_bytes()
    }

    pub fn handshake(&self, session: NetSessionId) -> NetHandshake {
        NetHandshake::new(session, self.registry_hash())
    }

    pub fn encode<T: Schema>(&self, value: &T) -> Result<NetComponentPayload, NetError> {
        let (component_id, entry) = self.entry_for::<T>()?;
        Ok(NetComponentPayload {
            component_id,
            bytes: encode_value(&entry.schema, value)?,
        })
    }

    pub fn decode<T: Schema>(
        &self,
        payload: &NetComponentPayload,
        limits: &NetDecodeLimits,
    ) -> Result<T, NetError> {
        let (component_id, _) = self.entry_for::<T>()?;
        if payload.component_id != component_id {
            return Err(NetError::UnknownComponent(payload.component_id));
        }
        let bytes = self.canonical_bytes(payload, limits)?;
        Ok(T::decode_postcard(&bytes)?)
    }

    fn entry_for<T: Schema>(&self) -> Result<(NetComponentId, &Entry), NetError> {
        let id = component_id(T::COMPONENT_ID);
        let entry = self.entry(id)?;
        if entry.ty != TypeId::of::<T>() {
            return Err(NetError::ComponentIdConflict(T::COMPONENT_ID));
        }
        Ok((id, entry))
    }

    pub(super) fn entry(&self, id: NetComponentId) -> Result<&Entry, NetError> {
        self.entries.get(&id).ok_or(NetError::UnknownComponent(id))
    }

    #[cfg(feature = "ecs")]
    pub(super) fn set_ecs(&mut self, id: NetComponentId, ops: super::ecs::ComponentOps) {
        self.entries.get_mut(&id).expect("registered component").ecs = Some(ops);
    }

    #[cfg(feature = "ecs")]
    pub(super) fn ecs_entries(
        &self,
    ) -> impl Iterator<Item = (NetComponentId, &super::ecs::ComponentOps)> {
        self.entries
            .iter()
            .filter_map(|(&id, entry)| entry.ecs.as_ref().map(|ops| (id, ops)))
    }

    pub(super) fn canonical_bytes(
        &self,
        payload: &NetComponentPayload,
        limits: &NetDecodeLimits,
    ) -> Result<Vec<u8>, NetError> {
        cap(
            "component bytes",
            payload.bytes.len(),
            limits.max_component_bytes,
        )?;
        let entry = self.entry(payload.component_id)?;
        let bytes = (entry.canonicalize)(&entry.schema, &payload.bytes)?;
        cap(
            "canonical component bytes",
            bytes.len(),
            limits.max_component_bytes,
        )?;
        Ok(bytes)
    }
}

fn component_id(name: &str) -> NetComponentId {
    let mut hash = blake3::Hasher::new_derive_key(NET_PROTOCOL_DOMAIN);
    hash.update(b"component");
    hash.update(name.as_bytes());
    let hash = hash.finalize();
    NetComponentId(u64::from_le_bytes(hash.as_bytes()[..8].try_into().unwrap()))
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
