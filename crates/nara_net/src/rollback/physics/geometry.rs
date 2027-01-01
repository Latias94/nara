//! Reuse canonical, unframed field bytes. Entity ordinals and dynamic solver state
//! are always encoded into the surrounding stream for the current scope.
use super::fields::Field;
use nara_app::{FixedBytes, FixedDigestError};
use nara_ecs::Entity;
use std::{
    any::{Any, TypeId},
    collections::HashMap,
    sync::Arc,
};

struct Entry {
    value: Box<dyn Any>,
    hash: blake3::Hash,
    used: bool,
}

#[derive(Default)]
pub(in crate::rollback) struct GeometryCache {
    entries: HashMap<(TypeId, Entity), Entry>,
    blobs: HashMap<blake3::Hash, Arc<[u8]>>,
    #[cfg(test)]
    encodes: usize,
}

impl GeometryCache {
    pub(in crate::rollback) fn pass<T, E>(
        &mut self,
        run: impl FnOnce(&mut Self) -> Result<T, E>,
    ) -> Result<T, E> {
        let result = run(self);
        self.finish_pass();
        result
    }

    // Retain exactly the last pass's working set. A retained
    // source value also prevents pointer reuse for immutable Arc-backed meshes.
    pub(in crate::rollback) fn finish_pass(&mut self) {
        self.entries
            .retain(|_, entry| std::mem::take(&mut entry.used));
        let live: std::collections::HashSet<_> =
            self.entries.values().map(|entry| entry.hash).collect();
        self.blobs.retain(|hash, _| live.contains(hash));
    }

    pub(super) fn get<T: Field + Clone + 'static>(
        &mut self,
        entity: Entity,
        value: &T,
        same: fn(&T, &T) -> bool,
    ) -> Result<Arc<[u8]>, FixedDigestError> {
        let key = (TypeId::of::<T>(), entity);
        if let Some(entry) = self.entries.get_mut(&key)
            && entry
                .value
                .downcast_ref::<T>()
                .is_some_and(|prior| same(prior, value))
        {
            entry.used = true;
            return Ok(self.blobs[&entry.hash].clone());
        }
        // Only geometry without entity references may use this path.
        let mut encoded = FixedBytes::new(&|_| None);
        value.write(&mut encoded);
        let bytes = encoded.try_finish()?;
        #[cfg(test)]
        {
            self.encodes += 1;
        }
        let hash = blake3::hash(&bytes);
        let blob = self.blobs.entry(hash).or_insert_with(|| bytes.into());
        self.entries.insert(
            key,
            Entry {
                value: Box::new(value.clone()),
                hash,
                used: true,
            },
        );
        Ok(blob.clone())
    }
}

/// Preserve the original FixedBytes layout without adding a length around cached fields.
pub(super) struct Stream<'a> {
    pub out: FixedBytes<'a>,
    prefix: Vec<u8>,
    ordinal: &'a dyn Fn(Entity) -> Option<u64>,
}
impl<'a> Stream<'a> {
    pub fn new(ordinal: &'a dyn Fn(Entity) -> Option<u64>) -> Self {
        Self {
            out: FixedBytes::new(ordinal),
            prefix: Vec::new(),
            ordinal,
        }
    }
    pub fn field<T: Field>(
        &mut self,
        cache: &mut GeometryCache,
        entity: Entity,
        value: &T,
    ) -> Result<(), FixedDigestError> {
        if let Some(blob) = value.cached(cache, entity) {
            let bytes =
                std::mem::replace(&mut self.out, FixedBytes::new(self.ordinal)).try_finish()?;
            self.prefix.extend(bytes);
            self.prefix.extend_from_slice(&blob?);
        } else {
            value.write(&mut self.out);
        }
        Ok(())
    }
    pub fn finish(mut self) -> Result<Vec<u8>, FixedDigestError> {
        let tail = self.out.try_finish()?;
        if self.prefix.is_empty() {
            return Ok(tail);
        }
        self.prefix.extend(tail);
        Ok(self.prefix)
    }
}

#[cfg(all(test, feature = "physics-3d"))]
#[test]
fn geometry_cache_preserves_wire_bytes_and_invalidates_mutations() {
    use nara_core::Vec3;
    use nara_physics3d::prelude::Collider3d;
    let mut cache = GeometryCache::default();
    let mut shape = Collider3d::TriMesh {
        vertices: vec![Vec3::ZERO, Vec3::X, Vec3::Y].into(),
        indices: vec![[0, 1, 2]].into(),
    };
    let encode = |cache: &mut GeometryCache, shape: &Collider3d| {
        let mut stream = Stream::new(&|_| Some(7));
        stream.out.tag(42);
        stream.field(cache, Entity::PLACEHOLDER, shape).unwrap();
        stream.out.tag(24);
        let bytes = stream.finish().unwrap();
        let mut expected = FixedBytes::new(&|_| Some(7));
        expected.tag(42);
        shape.write(&mut expected);
        expected.tag(24);
        assert_eq!(bytes, expected.try_finish().unwrap());
        cache.finish_pass();
        bytes
    };
    let first = encode(&mut cache, &shape);
    assert_eq!(first, encode(&mut cache, &shape));
    assert_eq!(cache.encodes, 1);
    if let Collider3d::TriMesh { vertices, .. } = &mut shape {
        Arc::make_mut(vertices)[0] = Vec3::Z;
    }
    assert_ne!(first, encode(&mut cache, &shape));
    assert_eq!(cache.encodes, 2);
    assert_eq!(cache.blobs.len(), 1);
}

#[test]
fn failed_passes_do_not_accumulate_orphaned_blobs() {
    let mut cache = GeometryCache::default();
    for value in 0..10u32 {
        let result: Result<(), _> = cache.pass(|cache| {
            cache.get(Entity::PLACEHOLDER, &value, PartialEq::eq)?;
            Err(FixedDigestError::NonFinite)
        });
        assert!(result.is_err());
        assert_eq!(cache.blobs.len(), 1);
    }
}

#[cfg(all(test, feature = "physics-2d"))]
#[test]
fn compact_box_compounds_reuse_cached_checkpoint_bytes() {
    use nara_core::Vec2;
    use nara_physics2d::{CompoundBox2d, CompoundCollider2d};
    let shape = CompoundCollider2d::new([CompoundBox2d {
        center: Vec2::ZERO,
        half_extents: Vec2::ONE,
    }])
    .unwrap();
    let mut cache = GeometryCache::default();
    let mut expected = FixedBytes::new(&|_| None);
    shape.write(&mut expected);
    let expected = expected.try_finish().unwrap();
    for value in [&shape, &shape.clone()] {
        let mut stream = Stream::new(&|_| None);
        stream
            .field(&mut cache, Entity::PLACEHOLDER, value)
            .unwrap();
        assert_eq!(stream.finish().unwrap(), expected);
        cache.finish_pass();
        assert_eq!(cache.encodes, 1);
    }
}
