//! Logical content accounting. The request counter never refunds work, even after eviction.
use super::super::{RawKeyedListPatch, RawRon, SceneAssetRecord};
use super::{expansion::edit_layer::SparseEditLayerRef, variant::ResolvedPrefabVariant, *};
use nara_reflect::{ComponentPropertyKey, ComponentValueShape as Shape, InsertAnchor};
use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

// Limit amplification independently of available RAM. Each cache tier retains at most a
// quarter of one request, leaving room for live documents and the expanded output.
pub(super) const MAX_CONTENT_BYTES: usize = 256 * 1024 * 1024;
pub(super) const CACHE_TIER_BYTES: usize = MAX_CONTENT_BYTES / 4;
#[derive(Debug, Default, Clone)]
pub(super) struct Budget(Arc<AtomicUsize>);
impl Budget {
    pub fn charge(&self, bytes: usize) -> Result<(), PrefabError> {
        self.0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes)
                    .filter(|&next| next <= MAX_CONTENT_BYTES)
            })
            .map(|_| ())
            .map_err(|_| PrefabError::ContentByteLimit {
                limit: MAX_CONTENT_BYTES,
            })
    }
    pub fn defaults(&self, shape: &Shape, value: &ComponentValue) -> Result<(), PrefabError> {
        use ComponentValue::{List, Map, Null};
        match (shape, value) {
            (Shape::Optional { value: inner }, v) if !matches!(v, Null) => {
                self.defaults(inner, v)?
            }
            (Shape::Record { members }, Map(map)) => {
                for m in members {
                    if let Some(v) = map.get(&m.name) {
                        self.defaults(&m.shape, v)?;
                    } else if let Some(v) = &m.default_value {
                        self.charge(m.name.len() + v.retained_bytes())?;
                        self.defaults(&m.shape, v)?;
                    }
                }
            }
            (Shape::Enum { variants }, Map(map)) => {
                if let Some((name, v)) = map.iter().next()
                    && let Some(inner) = variants
                        .iter()
                        .find(|m| m.name == *name)
                        .and_then(|m| m.payload.as_ref())
                {
                    self.defaults(inner, v)?;
                }
            }
            (Shape::List { item } | Shape::KeyedList { item, .. }, List(items)) => {
                for v in items {
                    self.defaults(item, v)?;
                }
            }
            (Shape::Map { value: inner }, Map(map)) => {
                for v in map.values() {
                    self.defaults(inner, v)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}
fn spare_bytes<T>(values: &Vec<T>) -> usize {
    (values.capacity() - values.len()) * size_of::<T>()
}
fn sum(bytes: impl Iterator<Item = usize>) -> usize {
    bytes.fold(0, usize::saturating_add)
}
fn key(k: &ComponentPropertyKey) -> usize {
    size_of_val(k)
        + match k {
            ComponentPropertyKey::String(s) => s.capacity(),
            _ => 0,
        }
}
fn anchor(a: &InsertAnchor) -> usize {
    match a {
        InsertAnchor::After(k) | InsertAnchor::Before(k) => key(k),
        _ => size_of_val(a),
    }
}
pub fn assets(map: &BTreeMap<String, SceneAssetRecord>) -> usize {
    sum(map
        .iter()
        .map(|(k, v)| 64 + k.capacity() + v.hint.as_str().len()))
}
fn edits(fields: &BTreeMap<String, RawRon>, lists: &BTreeMap<String, RawKeyedListPatch>) -> usize {
    sum(fields
        .iter()
        .map(|(k, v)| 64 + k.capacity() + v.as_ron().len()))
    .saturating_add(sum(lists.iter().map(|(k, p)| {
        128 + k.capacity()
            + spare_bytes(&p.insert)
            + spare_bytes(&p.reorder)
            + sum(p.remove.iter().map(key))
            + sum(p
                .insert
                .iter()
                .map(|i| 32 + anchor(&i.anchor) + i.value.as_ron().len()))
            + sum(p.reorder.iter().map(|r| key(&r.key) + anchor(&r.anchor)))
            + sum(p.patch.iter().map(|(k, fields)| {
                key(k)
                    + 32
                    + sum(fields
                        .iter()
                        .map(|(k, v)| 64 + k.capacity() + v.as_ron().len()))
            }))
    })))
}
pub fn layer(layer: SparseEditLayerRef<'_>) -> usize {
    edits(layer.overrides, layer.keyed_list_patches)
        .saturating_add(sum(layer.override_baselines.iter().map(|(k, b)| {
            64 + k.capacity() + b.value.as_ref().map_or(0, |v| v.as_ron().len())
        })))
}
fn components(map: &BTreeMap<ComponentTypeId, SceneComponent>) -> usize {
    sum(map.iter().map(|(id, record)| {
        64 + id.as_str().len()
            + match record {
                SceneComponent::Unknown(v) => v.type_id.as_str().len() + v.raw.as_ron().len(),
                SceneComponent::Known { value, .. } => value.retained_bytes(),
            }
    }))
}
pub fn row(row: &SceneEntity) -> usize {
    size_of_val(row)
        + row.name.capacity()
        + components(&row.components)
        + row.prefab.as_ref().map_or(0, |m| {
            layer(m.into())
                + components(&m.added_components)
                + sum(m.removed_components.iter().map(|id| 32 + id.as_str().len()))
        })
}
pub fn document(doc: &SceneDocument) -> usize {
    size_of_val(doc)
        + spare_bytes(&doc.entities)
        + spare_bytes(&doc.animation_targets.scopes)
        + assets(&doc.assets)
        + sum(doc.entities.iter().map(row))
        + doc.variant.as_ref().map_or(0, |v| {
            layer(v.into())
                + spare_bytes(&v.added_children)
                + sum(v.added_children.iter().map(row))
                + v.removed_children.len() * 32
        })
        + sum(doc
            .animation_targets
            .scopes
            .iter()
            .map(|s| 32 + s.len() * 64))
        + sum(doc
            .animation_targets
            .players
            .values()
            .map(|p| 64 + p.capacity() * 4))
}
pub fn provenance(
    fields: &BTreeMap<ComponentTypeId, BTreeMap<String, Vec<FieldLayerContribution>>>,
) -> usize {
    sum(fields.iter().map(|(id, map)| {
        64 + id.as_str().len()
            + sum(map.iter().map(|(k, stack)| {
                64 + k.capacity()
                    + spare_bytes(stack)
                    + sum(stack.iter().map(|c| size_of_val(c) + c.address.capacity()))
            }))
    }))
}
pub fn resolved(source: &ResolvedPrefabVariant) -> usize {
    let mut aliases = std::collections::BTreeSet::new();
    document(&source.document)
        + size_of_val(source)
        + source.declaring_assets.len() * 64
        + source.declaring_documents.len() * 64
        + source.variant_dependencies.len() * 32
        + spare_bytes(&source.deferred_overrides)
        + sum(source
            .mount_layers
            .values()
            .map(|layers| 64 + spare_bytes(layers)))
        + source.variant_edges.len() * 128
        + source.variant_override_counts.len() * 48
        + sum(source
            .variant_field_layers
            .values()
            .map(|fields| 64 + provenance(fields)))
        + sum(source
            .deferred_overrides
            .iter()
            .map(|d| 96 + d.address.capacity() + d.component.as_str().len()))
        + sum(source.mount_layers.values().flatten().map(|m| {
            128 + edits(&m.overrides, &m.keyed_list_patches)
                + if aliases.insert(m.asset) {
                    assets(&m.assets)
                } else {
                    0
                }
        }))
}

#[test]
fn cached_mounts_share_one_content_budget_and_a_new_request_resets_it() {
    let id = |n| EntityUuid::try_from_uuid(uuid::Uuid::from_u128(n)).unwrap();
    let asset = AssetId::try_from_uuid(uuid::Uuid::from_u128(7)).unwrap();
    let mut doc = SceneDocument::new(DocumentId::try_from_uuid(uuid::Uuid::from_u128(9)).unwrap());
    let mut template = doc.clone();
    let mut root = SceneEntity::new(id(1), "template");
    root.components.insert(
        ComponentTypeId::new("test.Payload"),
        SceneComponent::known(
            nara_reflect::ComponentSchemaVersion::ONE,
            ComponentValue::map([("bytes", ComponentValue::Bytes(vec![0; 16 * 1024]))]),
        ),
    );
    template.entities.push(root);
    for n in 2..6 {
        let mut mount = SceneEntity::new(id(n), "");
        mount.prefab = Some(crate::authoring::PrefabInstance::new(asset));
        doc.entities.push(mount);
    }
    let mut cache = PrefabResolverCache::new();
    let schemas = ComponentSchemaCatalog::default();
    let warm = expand_prefabs_with_cache(
        &doc,
        &schemas,
        ExpandOptions::default(),
        &mut cache,
        |_| Ok::<_, &str>(template.clone()),
        |_| {},
    )
    .unwrap();
    cache.begin_request();
    cache
        .budget()
        .charge(MAX_CONTENT_BYTES - 48 * 1024)
        .unwrap();
    let before = cache.hits();
    let result = expansion::expand(
        &doc,
        &schemas,
        expansion::Mode::Strict,
        ExpandOptions::default(),
        &mut cache,
        #[cfg(feature = "cook")]
        None,
        |_| Err("must hit"),
        |_| {},
    );
    assert!(matches!(result, Err(PrefabError::ContentByteLimit { .. })));
    assert!(cache.hits() >= before + 2);
    let fresh = expand_prefabs_with_cache(
        &doc,
        &schemas,
        ExpandOptions::default(),
        &mut cache,
        |_| Err("must hit"),
        |_| {},
    )
    .unwrap();
    assert_eq!(warm.document, fresh.document);
}
#[test]
fn nested_record_defaults_are_charged_per_list_item_before_materializing() {
    let mut m = nara_reflect::ComponentShapeMember::new(
        "value",
        Shape::scalar(nara_reflect::ComponentValueKind::String),
    );
    m.default_value = Some(ComponentValue::String("x".repeat(1024)));
    let shape = Shape::list(Shape::record_members([m]));
    let input = ComponentValue::List(vec![ComponentValue::Map(BTreeMap::new()); 8]);
    let budget = Budget::default();
    budget.charge(MAX_CONTENT_BYTES - 4096).unwrap();
    assert!(matches!(
        budget.defaults(&shape, &input),
        Err(PrefabError::ContentByteLimit { .. })
    ));
}
