use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Display,
    rc::Rc,
};

use nara_core::{AssetId, EntityUuid};
use nara_reflect::{ComponentSchemaCatalog, validate_component_value};
use thiserror::Error;

use super::{
    super::{
        OverrideBaseline, RawKeyedListPatch, RawRon, SceneComponent, SceneDocument,
        SceneDocumentError, SceneEntity,
    },
    MAX_EXPANDED_ENTITIES, PrefabError, PrefabOverrideError, PrefabOverridePath,
    address::{find_schema, split_target},
};

/// Number of inheritance edges, independent of nested prefab mounts.
pub const MAX_PREFAB_VARIANT_DEPTH: usize = 16;

/// Sparse edits in the base prefab's local UUID namespace. Use the existing
/// `component.field` or `child:<uuid>/...` syntax. Nested mounts retain their
/// own namespaces and are expanded after inheritance.
#[derive(Debug, Clone, PartialEq)]
pub struct PrefabVariant {
    pub base_prefab: AssetId,
    pub added_children: Vec<SceneEntity>,
    pub removed_children: BTreeSet<EntityUuid>,
    pub overrides: BTreeMap<String, RawRon>,
    pub override_baselines: BTreeMap<String, OverrideBaseline>,
    pub keyed_list_patches: BTreeMap<String, RawKeyedListPatch>,
}

impl PrefabVariant {
    #[must_use]
    pub fn new(base_prefab: AssetId) -> Self {
        Self {
            base_prefab,
            added_children: Vec::new(),
            removed_children: BTreeSet::new(),
            overrides: BTreeMap::new(),
            override_baselines: BTreeMap::new(),
            keyed_list_patches: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Error)]
pub enum PrefabVariantError {
    #[error("prefab inheritance cycle through {asset}")]
    InheritanceCycle { asset: AssetId },
    #[error("prefab inheritance exceeds {MAX_PREFAB_VARIANT_DEPTH} levels")]
    DepthExceeded,
    #[error("could not load base prefab {asset}: {message}")]
    Load { asset: AssetId, message: String },
    #[error(transparent)]
    Document(#[from] SceneDocumentError),
    #[error("expected an authored prefab with one root")]
    InvalidBase,
    #[error("cannot remove missing child or root {0}")]
    InvalidRemoval(EntityUuid),
    #[error("added child {0} requires a parent and a fresh UUID")]
    InvalidAddition(EntityUuid),
    #[error("conflicting inherited asset alias {0}")]
    AliasConflict(String),
    #[error("variant exceeds {MAX_EXPANDED_ENTITIES} entities")]
    EntityLimit,
    #[error("invalid variant override '{address}': {source}")]
    Override {
        address: String,
        #[source]
        source: Box<PrefabOverrideError>,
    },
}

impl PrefabVariantError {
    fn field(address: &str, source: PrefabOverrideError) -> Self {
        Self::Override {
            address: address.to_owned(),
            source: Box::new(source),
        }
    }
}

/// Resolve only inheritance, preserving prefab-local references for normal expansion.
/// The result carries the leaf document ID and is independent of prior resolutions.
pub fn resolve_prefab_variant_chain<E: Display>(
    prefab: AssetId,
    source: &SceneDocument,
    schemas: &ComponentSchemaCatalog,
    mut load: impl FnMut(AssetId) -> Result<SceneDocument, E>,
) -> Result<SceneDocument, PrefabVariantError> {
    resolve(prefab, Rc::new(source.clone()), schemas, |id| {
        load(id).map(Rc::new)
    })
}

/// Cache original documents, so sharing a base across multiple mounts does not
/// reread the source or shorten the measured depth of another chain.
pub(super) fn loader<E: Display>(
    schemas: &ComponentSchemaCatalog,
    mut load: impl FnMut(AssetId) -> Result<SceneDocument, E>,
) -> impl FnMut(AssetId) -> Result<Rc<SceneDocument>, PrefabError> {
    let mut originals = BTreeMap::new();
    let mut read = move |asset| {
        if let Some(doc) = originals.get(&asset) {
            return Ok(Rc::clone(doc));
        }
        let mut doc = load(asset)?;
        doc.entities.sort_unstable_by_key(|row| row.id);
        let doc = Rc::new(doc);
        originals.insert(asset, Rc::clone(&doc));
        Ok::<_, E>(doc)
    };
    move |asset| {
        let doc = read(asset).map_err(|e| PrefabError::Load {
            asset,
            message: e.to_string(),
        })?;
        if doc.variant.is_none() {
            return Ok(doc);
        }
        resolve(asset, doc, schemas, &mut read)
            .map(Rc::new)
            .map_err(|e| PrefabError::Variant(Box::new(e)))
    }
}

fn resolve<E: Display>(
    prefab: AssetId,
    mut doc: Rc<SceneDocument>,
    schemas: &ComponentSchemaCatalog,
    mut load: impl FnMut(AssetId) -> Result<Rc<SceneDocument>, E>,
) -> Result<SceneDocument, PrefabVariantError> {
    let mut visited = BTreeSet::from([prefab]);
    let mut layers = Vec::new();
    while let Some(variant) = &doc.variant {
        let asset = variant.base_prefab;
        if !visited.insert(asset) {
            return Err(PrefabVariantError::InheritanceCycle { asset });
        }
        if layers.len() == MAX_PREFAB_VARIANT_DEPTH {
            return Err(PrefabVariantError::DepthExceeded);
        }
        doc.validate()?;
        layers.push(doc);
        doc = load(asset).map_err(|error| PrefabVariantError::Load {
            asset,
            message: error.to_string(),
        })?;
    }
    if doc.entities.len() > MAX_EXPANDED_ENTITIES {
        return Err(PrefabVariantError::EntityLimit);
    }
    doc.validate()?;
    let mut roots = doc.entities.iter().filter(|e| e.parent.is_none());
    let root = roots.next().ok_or(PrefabVariantError::InvalidBase)?.id;
    if roots.next().is_some() || !doc.animation_targets.is_empty() {
        return Err(PrefabVariantError::InvalidBase);
    }
    let mut result = Rc::unwrap_or_clone(doc);
    result.entities.sort_unstable_by_key(|row| row.id);
    for layer in layers.into_iter().rev() {
        let edits = layer
            .variant
            .as_ref()
            .ok_or(PrefabVariantError::InvalidBase)?;
        result.id = layer.id;
        for (name, record) in &layer.assets {
            if result
                .assets
                .get(name)
                .is_some_and(|old| old.id != record.id)
            {
                return Err(PrefabVariantError::AliasConflict(name.clone()));
            }
            result.assets.insert(name.clone(), record.clone());
        }
        edits.apply(&mut result, root, schemas)?;
    }
    Ok(result)
}

impl PrefabVariant {
    fn apply(
        &self,
        doc: &mut SceneDocument,
        root: EntityUuid,
        schemas: &ComponentSchemaCatalog,
    ) -> Result<(), PrefabVariantError> {
        let mut children = BTreeMap::<_, Vec<_>>::new();
        let mut inherited = BTreeSet::new();
        for row in &doc.entities {
            inherited.insert(row.id);
            if let Some(parent) = row.parent {
                children.entry(parent).or_default().push(row.id);
            }
        }
        let mut pending = Vec::new();
        for &id in &self.removed_children {
            if id == root || !inherited.contains(&id) {
                return Err(PrefabVariantError::InvalidRemoval(id));
            }
            pending.push(id);
        }
        let mut removed = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if removed.insert(id)
                && let Some(rows) = children.remove(&id)
            {
                pending.extend(rows);
            }
        }
        doc.entities.retain(|row| !removed.contains(&row.id));
        if self.added_children.len() > MAX_EXPANDED_ENTITIES - doc.entities.len() {
            return Err(PrefabVariantError::EntityLimit);
        }
        for child in &self.added_children {
            if child.parent.is_none() || inherited.contains(&child.id) {
                return Err(PrefabVariantError::InvalidAddition(child.id));
            }
        }
        self.apply_fields(doc, root, schemas)?;
        doc.entities.extend_from_slice(&self.added_children);
        doc.entities.sort_unstable_by_key(|row| row.id);
        doc.validate()?;
        Ok(())
    }

    fn apply_fields(
        &self,
        doc: &mut SceneDocument,
        root: EntityUuid,
        schemas: &ComponentSchemaCatalog,
    ) -> Result<(), PrefabVariantError> {
        let mut edits = BTreeMap::new();
        for (address, raw) in &self.overrides {
            let invalid = |error| PrefabVariantError::field(address, error);
            let (ids, tail) = split_target(address).map_err(invalid)?;
            let id = match ids.as_slice() {
                [] => root,
                [id] => *id,
                _ => return Err(invalid(PrefabOverrideError::InvalidPath)),
            };
            let index = doc
                .entities
                .binary_search_by_key(&id, |e| e.id)
                .map_err(|_| invalid(PrefabOverrideError::MissingTarget))?;
            let path =
                PrefabOverridePath::parse_target(Vec::new(), tail, schemas, &doc.entities[index])
                    .map_err(invalid)?;
            edits
                .entry((index, path.component().clone()))
                .or_insert_with(Vec::new)
                .push((path, address, raw));
        }
        for ((index, component), mut fields) in edits {
            fields.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            let Some((_, first_address, _)) = fields.first() else {
                continue;
            };
            let invalid_component = |error| PrefabVariantError::field(first_address, error);
            let Some(SceneComponent::Known { version, value }) =
                doc.entities[index].components.get_mut(&component)
            else {
                return Err(invalid_component(PrefabOverrideError::OpaqueComponent(
                    component,
                )));
            };
            let schema = find_schema(schemas, &component).ok_or_else(|| {
                invalid_component(PrefabOverrideError::MissingSchema(component.clone()))
            })?;
            if *version != schema.version() {
                return Err(invalid_component(PrefabOverrideError::VersionMismatch {
                    stored: *version,
                    current: schema.version(),
                }));
            }
            let mut previous: Option<(&PrefabOverridePath, &str)> = None;
            for (path, address, raw) in &fields {
                let invalid = |error| PrefabVariantError::field(address, error);
                if let Some((prev, key)) = previous
                    && path.field().segments().starts_with(prev.field().segments())
                {
                    return Err(invalid(PrefabOverrideError::OverlappingField(
                        key.to_owned(),
                    )));
                }
                previous = Some((path, address));
                let replacement = path
                    .decode_replacement(raw, schemas, &doc.assets)
                    .map_err(invalid)?;
                value
                    .set_path(path.field(), replacement)
                    .map_err(|e| invalid(e.into()))?;
            }
            validate_component_value(schema, &*value).map_err(|e| invalid_component(e.into()))?;
        }
        Ok(())
    }
}
