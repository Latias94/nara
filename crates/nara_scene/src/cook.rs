//! Compiles authored scenes and reusable prefabs to their runtime formats.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    fmt::Display,
};

use nara_asset::{AssetProductRef, AssetReferenceDemand, cooked::MAX_NPAK_ENTRY_BYTES};
use nara_core::{AssetId, EntityUuid};
use nara_reflect::{
    __macro_support::write_postcard_field, ComponentCodecError, ComponentRegistryError,
    ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId,
    PostcardReference, Schema,
};
use nara_scene_data::authoring::prefab::{
    ExpandOptions, PrefabResolverCache, TemplateEntityBinding, TemplateMountBindings,
    expand_prefabs_with_cache, expand_template, expand_template_for_editor,
    expand_template_with_cache,
};
use thiserror::Error;

use nara_scene_data::AnimationTargetBindings;

use crate::{
    Name,
    authoring::{
        SceneDocument, SceneDocumentError, builtin_component_schemas,
        prefab::{ExpandedScene, PrefabError},
    },
    components::validate_builtin_component,
    cooked::wire,
    prefab_identity::{
        MAX_EXPANDED_ENTITIES, PREFAB_LINEAGE_COMPONENTS, PrefabRootBindings, PrefabRootField,
    },
};

/// A cooked scene and its stable dependency inventory.
#[derive(Debug)]
pub struct CookedSceneOutput {
    pub bytes: Vec<u8>,
    /// Immediate runtime products preloaded before activation, in source and product UUID order.
    pub asset_dependencies: Vec<AssetProductRef>,
    /// Deferred runtime products packaged into archives and resolved on demand.
    pub deferred_asset_dependencies: Vec<AssetProductRef>,
    /// Source prefabs read during expansion, in UUID order.
    pub prefab_dependencies: Vec<AssetId>,
}

/// A cooked prefab, the product dependencies of its flattened components, and the
/// source prefab inputs read during expansion (excluding the prefab being cooked).
#[derive(Debug)]
pub struct CookedPrefabOutput {
    pub bytes: Vec<u8>,
    pub asset_dependencies: Vec<AssetProductRef>,
    pub deferred_asset_dependencies: Vec<AssetProductRef>,
    pub prefab_dependencies: Vec<AssetId>,
}

/// Compiles a self-contained prefab and its nested mounts to NPRF.
pub fn cook_prefab<E: Display>(
    prefab: AssetId,
    source: &SceneDocument,
    schemas: &ComponentSchemaCatalog,
    load_prefab: impl FnMut(AssetId) -> Result<SceneDocument, E>,
) -> Result<CookedPrefabOutput, CookSceneError> {
    PrefabCook::prepare(prefab, source, schemas, load_prefab)?.encode()
}

/// The expansion stage of prefab Cook. Build the cache key from the observed source reads
/// before calling [`Self::encode`] on a cache miss.
pub struct PrefabCook {
    root: EntityUuid,
    expanded: ExpandedScene,
    mount_bindings: TemplateMountBindings,
    schemas: ComponentSchemaCatalog,
    prefab_dependencies: Vec<AssetId>,
}

impl PrefabCook {
    pub fn prepare<E: Display>(
        prefab: AssetId,
        source: &SceneDocument,
        schemas: &ComponentSchemaCatalog,
        load_prefab: impl FnMut(AssetId) -> Result<SceneDocument, E>,
    ) -> Result<Self, CookSceneError> {
        Self::prepare_mode(prefab, source, schemas, load_prefab, false)
    }

    /// Prepares a template exposing its known product links for read-only inspection.
    pub fn prepare_for_inspection<E: Display>(
        prefab: AssetId,
        source: &SceneDocument,
        schemas: &ComponentSchemaCatalog,
        load_prefab: impl FnMut(AssetId) -> Result<SceneDocument, E>,
    ) -> Result<Self, CookSceneError> {
        Self::prepare_mode(prefab, source, schemas, load_prefab, true)
    }

    fn prepare_mode<E: Display>(
        prefab: AssetId,
        source: &SceneDocument,
        schemas: &ComponentSchemaCatalog,
        mut load_prefab: impl FnMut(AssetId) -> Result<SceneDocument, E>,
        inspection: bool,
    ) -> Result<Self, CookSceneError> {
        let schemas = with_builtins(schemas)?;
        let mut prefabs = BTreeSet::new();
        let load = |asset| {
            let document = load_prefab(asset)?;
            prefabs.insert(asset);
            Ok::<_, E>(document)
        };
        let (root, mut expanded, mount_bindings) = if inspection {
            expand_template_for_editor(prefab, source, &schemas, load)?
        } else {
            expand_template(prefab, source, &schemas, load)?
        };
        prefabs.extend(expanded.prefab_dependencies.iter().copied());
        prefabs.remove(&prefab);
        if inspection {
            for entity in &mut expanded.document.entities {
                entity
                    .components
                    .retain(|_, component| component.value().is_some());
            }
        }
        Ok(Self {
            root,
            expanded,
            mount_bindings,
            schemas,
            prefab_dependencies: prefabs.into_iter().collect(),
        })
    }

    pub fn prepare_with_cache<E: Display>(
        prefab: AssetId,
        source: &SceneDocument,
        schemas: &ComponentSchemaCatalog,
        cache: &mut PrefabResolverCache,
        load_prefab: impl FnMut(AssetId) -> Result<SceneDocument, E>,
    ) -> Result<Self, CookSceneError> {
        let schemas = with_builtins(schemas)?;
        let mut prefabs = BTreeSet::new();
        let (root, expanded, mount_bindings) = expand_template_with_cache(
            prefab,
            source,
            &schemas,
            ExpandOptions::default(),
            cache,
            load_prefab,
            |dep| {
                if dep != prefab {
                    prefabs.insert(dep);
                }
            },
        )?;
        prefabs.extend(expanded.prefab_dependencies.iter().copied());
        prefabs.remove(&prefab);
        Ok(Self {
            root,
            expanded,
            mount_bindings,
            schemas,
            prefab_dependencies: prefabs.into_iter().collect(),
        })
    }

    pub fn prefab_dependencies(&self) -> &[AssetId] {
        &self.prefab_dependencies
    }

    pub fn encode(self) -> Result<CookedPrefabOutput, CookSceneError> {
        let output = encode_flattened(&self.expanded.document, &self.schemas, Some(&self))?;
        Ok(CookedPrefabOutput {
            bytes: output.bytes,
            asset_dependencies: output.asset_dependencies,
            deferred_asset_dependencies: output.deferred_asset_dependencies,
            prefab_dependencies: self.prefab_dependencies,
        })
    }
}

/// Expands prefab instances and sparse overrides before compiling the scene.
pub fn cook_scene<E: Display>(
    source: &SceneDocument,
    schemas: &ComponentSchemaCatalog,
    load_prefab: impl FnMut(AssetId) -> Result<SceneDocument, E>,
) -> Result<CookedSceneOutput, CookSceneError> {
    let mut cache = PrefabResolverCache::new();
    cook_scene_with_cache(source, schemas, &mut cache, load_prefab)
}

/// Like [`cook_scene`], reusing a scoped [`PrefabResolverCache`] while recording all transitive
/// prefab dependencies (including on cache hits).
pub fn cook_scene_with_cache<E: Display>(
    source: &SceneDocument,
    schemas: &ComponentSchemaCatalog,
    cache: &mut PrefabResolverCache,
    load_prefab: impl FnMut(AssetId) -> Result<SceneDocument, E>,
) -> Result<CookedSceneOutput, CookSceneError> {
    let schemas = with_builtins(schemas)?;
    let mut prefabs = BTreeSet::new();
    let expanded = expand_prefabs_with_cache(
        source,
        &schemas,
        ExpandOptions::default(),
        cache,
        load_prefab,
        |dep| {
            prefabs.insert(dep);
        },
    )?;
    prefabs.extend(expanded.prefab_dependencies.iter().copied());
    let mut output = encode_flattened(&expanded.document, &schemas, None)?;
    output.prefab_dependencies = prefabs.into_iter().collect();
    Ok(output)
}

/// Compiles a document whose prefab instances have already been expanded.
pub fn cook_flattened_scene(
    source: &SceneDocument,
    schemas: &ComponentSchemaCatalog,
) -> Result<CookedSceneOutput, CookSceneError> {
    encode_flattened(source, &with_builtins(schemas)?, None)
}

fn with_builtins(
    schemas: &ComponentSchemaCatalog,
) -> Result<ComponentSchemaCatalog, CookSceneError> {
    let builtins = builtin_component_schemas()?;
    let mut components: Vec<_> = schemas
        .components()
        .iter()
        .filter(|schema| builtins.iter().all(|builtin| builtin.id() != schema.id()))
        .cloned()
        .collect();
    components.extend(builtins);
    Ok(ComponentSchemaCatalog::from_components(components)?)
}

fn encode_flattened(
    source: &SceneDocument,
    schemas: &ComponentSchemaCatalog,
    prefab: Option<&PrefabCook>,
) -> Result<CookedSceneOutput, CookSceneError> {
    let entity_count = source.entities.len();
    if entity_count > MAX_EXPANDED_ENTITIES {
        return Err(CookSceneError::Length("entity table"));
    }
    if source.variant.is_some() {
        return Err(SceneDocumentError::UnresolvedVariant.into());
    }
    source.validate()?;
    let mut entities = Vec::new();
    entities.try_reserve_exact(entity_count)?;
    entities.extend(&source.entities);
    entities.sort_unstable_by_key(|row| row.id);

    let mut remaining_bytes = MAX_NPAK_ENTRY_BYTES;
    // Versioned header, dependency counts, and entity rows. NPRF adds a root slot and namespace rows.
    let fixed_bytes = if prefab.is_some() {
        36 + 8 + entity_count * (2 * wire::ENTITY_ROW_LEN)
    } else {
        32 + 8 + entity_count * wire::ENTITY_ROW_LEN
    };
    spend_product_bytes(&mut remaining_bytes, fixed_bytes)?;
    let names = Name::type_schema()?;
    let mut name_column = EncodedColumn::new(&names);
    let binding_schema = prefab
        .map(|_| PrefabRootBindings::type_schema())
        .transpose()?;
    let mut binding_column = binding_schema.as_ref().map(EncodedColumn::new);
    let mut component_columns = BTreeMap::<&ComponentTypeId, EncodedColumn<'_>>::new();
    let mut assets = BTreeSet::new();
    let mut deferred_assets = BTreeSet::new();
    for (index, entity) in (0..entity_count as u32).zip(&entities) {
        if entity.prefab.is_some() {
            return Err(CookSceneError::UnexpandedPrefab(entity.id));
        }
        let mut name = Vec::new();
        write_postcard_field(&mut name, &entity.name, "value")?;
        name_column.push(index, &name, &mut remaining_bytes)?;
        if let Some((prefab, column)) = prefab.zip(binding_column.as_mut()) {
            let mut fields = Vec::new();
            for (component, paths) in prefab.mount_bindings.entity_fields(entity.id) {
                for (path, binding) in paths {
                    let authored = match binding {
                        TemplateEntityBinding::MountFallback(authored) => authored,
                        TemplateEntityBinding::Unresolved(target) => {
                            return Err(CookSceneError::MissingEntityReference {
                                entity: entity.id,
                                component: component.clone(),
                                target: *target,
                            });
                        }
                    };
                    fields.push(PrefabRootField {
                        component: component.to_string(),
                        path: path.to_string(),
                        authored: authored.to_string(),
                    });
                }
            }
            let animation_fallback = prefab.mount_bindings.has_animation_fallback(entity.id);
            if !fields.is_empty() || animation_fallback {
                let bindings = PrefabRootBindings {
                    fields,
                    animation_fallback,
                };
                column.push(index, &bindings.encode_postcard()?, &mut remaining_bytes)?;
            }
        }
        for (id, component) in &entity.components {
            if id == names.id()
                || prefab.is_some()
                    && (id.as_str() == PrefabRootBindings::COMPONENT_ID
                        || PREFAB_LINEAGE_COMPONENTS.contains(&id.as_str()))
            {
                return Err(CookSceneError::ReservedComponent(id.clone()));
            }
            let value = component.value().ok_or_else(|| CookSceneError::Opaque {
                entity: entity.id,
                component: id.clone(),
                version: component.version(),
            })?;
            let column = match component_columns.entry(id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let schema = resolve_schema(schemas, id).ok_or_else(|| {
                        CookSceneError::MissingSchema {
                            entity: entity.id,
                            component: id.clone(),
                        }
                    })?;
                    if !schema.supports_postcard() {
                        return Err(CookSceneError::Component {
                            entity: entity.id,
                            component: id.clone(),
                            source: ComponentCodecError::PostcardUnavailable,
                        });
                    }
                    entry.insert(EncodedColumn::new(schema))
                }
            };
            if component.version() != column.schema.version() {
                return Err(CookSceneError::VersionMismatch {
                    entity: entity.id,
                    component: id.clone(),
                    stored: component.version(),
                    expected: column.schema.version(),
                });
            }
            if !column.schema.has_value_validator() {
                validate_builtin_component(id.as_str(), value.into()).map_err(|source| {
                    CookSceneError::Component {
                        entity: entity.id,
                        component: id.clone(),
                        source,
                    }
                })?;
            }

            let mut missing = None;
            let payload = column
                .schema
                .encode_postcard_value_with_references(value, |reference| match reference {
                    PostcardReference::Asset {
                        reference: asset,
                        demand,
                    } => match demand {
                        AssetReferenceDemand::Immediate => {
                            assets.insert(asset);
                        }
                        AssetReferenceDemand::Deferred => {
                            deferred_assets.insert(asset);
                        }
                    },
                    PostcardReference::Entity(target) => {
                        if missing.is_none()
                            && entities
                                .binary_search_by_key(&target, |row| row.id)
                                .is_err()
                        {
                            missing = Some(target);
                        }
                    }
                })
                .map_err(|source| CookSceneError::Component {
                    entity: entity.id,
                    component: id.clone(),
                    source,
                })?;
            if let Some(target) = missing {
                return Err(CookSceneError::MissingEntityReference {
                    entity: entity.id,
                    component: id.clone(),
                    target,
                });
            }
            column.push(index, &payload, &mut remaining_bytes)?;
        }
    }

    let column_count = component_columns.len()
        + usize::from(entity_count != 0)
        + usize::from(
            binding_column
                .as_ref()
                .is_some_and(|column| column.rows != 0),
        );
    if column_count > wire::MAX_COMPONENT_COLUMNS {
        return Err(CookSceneError::Length("component columns"));
    }
    let mut columns = Vec::new();
    columns.try_reserve_exact(column_count)?;
    columns.extend(component_columns.into_values());
    if entity_count != 0 {
        columns.push(name_column);
    }
    columns.extend(binding_column.filter(|column| column.rows != 0));
    columns.sort_unstable_by_key(|column| column.type_hash);
    for pair in columns.windows(2) {
        if pair[0].type_hash == pair[1].type_hash {
            return Err(CookSceneError::TypeHashCollision {
                first: pair[0].schema.id().clone(),
                second: pair[1].schema.id().clone(),
            });
        }
    }

    deferred_assets.retain(|asset| !assets.contains(asset));
    let assets = encode_asset_table(assets, &mut remaining_bytes)?;
    let deferred_assets = encode_asset_table(deferred_assets, &mut remaining_bytes)?;
    let animation_targets =
        encode_animation_targets(&source.valid_animation_targets(), &mut remaining_bytes)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(MAX_NPAK_ENTRY_BYTES - remaining_bytes)?;
    bytes.extend_from_slice(if prefab.is_some() {
        wire::PREFAB_MAGIC
    } else {
        wire::MAGIC
    });
    bytes.extend_from_slice(&wire::VERSION.to_le_bytes());
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    bytes.extend_from_slice(&(entity_count as u32).to_le_bytes());
    if let Some(prefab) = prefab {
        let root_slot = entities
            .binary_search_by_key(&prefab.root, |row| row.id)
            .map_err(|_| CookSceneError::PrefabLayout)?;
        bytes.extend_from_slice(&(root_slot as u32).to_le_bytes());
    }
    bytes.extend_from_slice(&length(columns.len(), "component columns")?.to_le_bytes());
    bytes.extend_from_slice(&wire::schema_digest(
        columns
            .iter()
            .map(|column| (column.type_hash, &column.schema_hash)),
    ));

    bytes.extend_from_slice(&length(assets.len(), "asset dependencies")?.to_le_bytes());
    for reference in &assets {
        bytes.extend_from_slice(&reference.to_bytes());
    }
    bytes.extend_from_slice(
        &length(deferred_assets.len(), "deferred asset dependencies")?.to_le_bytes(),
    );
    for reference in &deferred_assets {
        bytes.extend_from_slice(&reference.to_bytes());
    }

    let paths = prefab
        .map(|prefab| {
            entities
                .iter()
                .map(|entity| {
                    prefab
                        .expanded
                        .provenance
                        .get(&entity.id)
                        .filter(|origin| origin.instance == prefab.root)
                        .map(|origin| origin.child_path.as_slice())
                        .ok_or(CookSceneError::PrefabLayout)
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    let slots = paths.as_ref().map(|paths| {
        paths
            .iter()
            .zip(0..entity_count as i32)
            .map(|(&path, slot)| (path, slot))
            .collect::<BTreeMap<_, _>>()
    });
    for (slot, entity) in entities.iter().enumerate() {
        let parent = match entity.parent {
            Some(parent) => entities
                .binary_search_by_key(&parent, |row| row.id)
                .map_err(|_| SceneDocumentError::MissingParent {
                    entity: entity.id,
                    parent,
                })? as i32,
            None => wire::ROOT_PARENT,
        };
        bytes.extend_from_slice(entity.id.as_uuid().as_bytes());
        bytes.extend_from_slice(&parent.to_le_bytes());
        if let Some((paths, slots)) = paths.as_ref().zip(slots.as_ref()) {
            let (namespace, segment) = match paths[slot].split_last() {
                Some((&segment, prefix)) => (
                    *slots.get(prefix).ok_or(CookSceneError::PrefabLayout)?,
                    segment,
                ),
                None => (wire::ROOT_PARENT, entity.id),
            };
            bytes.extend_from_slice(&namespace.to_le_bytes());
            bytes.extend_from_slice(segment.as_uuid().as_bytes());
        }
    }
    for column in columns {
        bytes.extend_from_slice(&column.type_hash.to_le_bytes());
        bytes.extend_from_slice(&column.schema_hash);
        bytes.extend_from_slice(&column.rows.to_le_bytes());
        bytes.extend_from_slice(&length(column.bytes.len(), "component column")?.to_le_bytes());
        bytes.extend_from_slice(&column.bytes);
    }
    bytes.extend_from_slice(&animation_targets);
    debug_assert_eq!(bytes.len(), MAX_NPAK_ENTRY_BYTES - remaining_bytes);
    Ok(CookedSceneOutput {
        bytes,
        asset_dependencies: assets,
        deferred_asset_dependencies: deferred_assets,
        prefab_dependencies: Vec::new(),
    })
}

fn spend_product_bytes(remaining: &mut usize, bytes: usize) -> Result<(), CookSceneError> {
    *remaining = remaining
        .checked_sub(bytes)
        .ok_or(CookSceneError::Length("product byte budget"))?;
    Ok(())
}

fn encode_asset_table(
    assets: BTreeSet<AssetProductRef>,
    remaining_bytes: &mut usize,
) -> Result<Vec<AssetProductRef>, CookSceneError> {
    if assets.len() > wire::MAX_ASSET_REFS {
        return Err(CookSceneError::Length("asset dependencies"));
    }
    spend_product_bytes(remaining_bytes, assets.len() * wire::PRODUCT_REF_LEN)?;
    let mut ordered = Vec::new();
    ordered.try_reserve_exact(assets.len())?;
    ordered.extend(assets);
    Ok(ordered)
}

fn encode_animation_targets(
    targets: &AnimationTargetBindings,
    remaining_bytes: &mut usize,
) -> Result<Vec<u8>, CookSceneError> {
    if targets.scopes().len() > wire::MAX_ANIMATION_SCOPES {
        return Err(CookSceneError::Length("animation scopes"));
    }
    // Order shared maps by their first use, independent of expansion or snapshot merge order.
    let mut indices = BTreeMap::new();
    let mut scopes = Vec::new();
    scopes.try_reserve_exact(targets.scopes().len())?;
    let mut remaining_bindings = wire::MAX_ANIMATION_BINDINGS;
    let mut size = 8;
    for &index in targets.players().values().flatten() {
        if let Entry::Vacant(entry) = indices.entry(index) {
            entry.insert(length(scopes.len(), "animation scopes")?);
            let scope = &targets.scopes()[index as usize];
            remaining_bindings = remaining_bindings
                .checked_sub(scope.len())
                .ok_or(CookSceneError::Length("animation bindings"))?;
            size += 4 + scope.len() * 2 * wire::UUID_LEN;
            scopes.push(scope);
        }
    }
    for order in targets.players().values() {
        size += wire::UUID_LEN + 4 + order.len() * 4;
    }
    spend_product_bytes(remaining_bytes, size)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size)?;
    bytes.extend_from_slice(&length(scopes.len(), "animation scopes")?.to_le_bytes());
    for scope in scopes {
        bytes.extend_from_slice(&length(scope.len(), "animation scope entries")?.to_le_bytes());
        for (local, expanded) in scope {
            bytes.extend_from_slice(local.as_uuid().as_bytes());
            bytes.extend_from_slice(expanded.as_uuid().as_bytes());
        }
    }
    bytes.extend_from_slice(
        &length(targets.players().len(), "animation target owners")?.to_le_bytes(),
    );
    for (owner, order) in targets.players() {
        bytes.extend_from_slice(owner.as_uuid().as_bytes());
        bytes.extend_from_slice(&length(order.len(), "animation lookup scopes")?.to_le_bytes());
        for index in order {
            bytes.extend_from_slice(&indices[index].to_le_bytes());
        }
    }
    Ok(bytes)
}

fn resolve_schema<'a>(
    catalog: &'a ComponentSchemaCatalog,
    id: &ComponentTypeId,
) -> Option<&'a ComponentSchema> {
    let schemas = catalog.components();
    let index = schemas
        .binary_search_by(|schema| schema.id().cmp(id))
        .ok()?;
    schemas.get(index)
}

fn length(value: usize, section: &'static str) -> Result<u32, CookSceneError> {
    u32::try_from(value).map_err(|_| CookSceneError::Length(section))
}

struct EncodedColumn<'a> {
    schema: &'a ComponentSchema,
    type_hash: u64,
    schema_hash: [u8; 32],
    rows: u32,
    bytes: Vec<u8>,
}

impl<'a> EncodedColumn<'a> {
    fn new(schema: &'a ComponentSchema) -> Self {
        Self {
            schema,
            type_hash: wire::type_hash(schema.id().as_str()),
            schema_hash: *schema.postcard_schema_hash().as_bytes(),
            rows: 0,
            bytes: Vec::new(),
        }
    }

    fn push(
        &mut self,
        index: u32,
        payload: &[u8],
        remaining_bytes: &mut usize,
    ) -> Result<(), CookSceneError> {
        let payload_len = length(payload.len(), "component payload")?;
        spend_product_bytes(remaining_bytes, payload.len())?;
        spend_product_bytes(remaining_bytes, wire::COLUMN_ROW_HEADER_LEN)?;
        if self.rows == 0 {
            spend_product_bytes(remaining_bytes, wire::COLUMN_HEADER_LEN)?;
        }
        let additional = wire::COLUMN_ROW_HEADER_LEN + payload.len();
        let required = self.bytes.len() + additional;
        if required > self.bytes.capacity() {
            let grown = (2 * self.bytes.capacity()).min(required + *remaining_bytes);
            self.bytes
                .try_reserve_exact(grown.max(required) - self.bytes.len())?;
        }
        self.bytes.extend_from_slice(&index.to_le_bytes());
        self.bytes.extend_from_slice(&payload_len.to_le_bytes());
        self.bytes.extend_from_slice(payload);
        self.rows += 1;
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum CookSceneError {
    #[error(transparent)]
    Document(#[from] SceneDocumentError),
    #[error(transparent)]
    Prefab(#[from] PrefabError),
    #[error(transparent)]
    Schema(#[from] ComponentCodecError),
    #[error(transparent)]
    InvalidSchema(#[from] ComponentRegistryError),
    #[error("cooked {0} exceeds the format length limit")]
    Length(&'static str),
    #[error("could not allocate cooked scene data: {0}")]
    Allocation(#[from] std::collections::TryReserveError),
    #[error("Cook input still contains a prefab instance at entity {0}")]
    UnexpandedPrefab(EntityUuid),
    #[error("Cook reserves the component '{0}' for generated data")]
    ReservedComponent(ComponentTypeId),
    #[error("cooked component type hash collides for '{first}' and '{second}'")]
    TypeHashCollision {
        first: ComponentTypeId,
        second: ComponentTypeId,
    },
    #[error("no Schema for component '{component}' on {entity}")]
    MissingSchema {
        entity: EntityUuid,
        component: ComponentTypeId,
    },
    #[error("opaque component '{component}' v{version:?} on {entity} cannot be cooked")]
    Opaque {
        entity: EntityUuid,
        component: ComponentTypeId,
        version: ComponentSchemaVersion,
    },
    #[error(
        "component '{component}' on {entity} has incompatible version {stored:?}, expected {expected:?}"
    )]
    VersionMismatch {
        entity: EntityUuid,
        component: ComponentTypeId,
        stored: ComponentSchemaVersion,
        expected: ComponentSchemaVersion,
    },
    #[error("could not encode component '{component}' on {entity}: {source}")]
    Component {
        entity: EntityUuid,
        component: ComponentTypeId,
        #[source]
        source: ComponentCodecError,
    },
    #[error("component '{component}' on {entity} refers to missing entity {target}")]
    MissingEntityReference {
        entity: EntityUuid,
        component: ComponentTypeId,
        target: EntityUuid,
    },
    #[error("expanded prefab entities do not match their namespace layout")]
    PrefabLayout,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        authoring::SceneEntity,
        cooked::{CookedScene, CookedSceneError},
    };
    use uuid::Uuid;

    fn document(entity_count: usize) -> SceneDocument {
        let mut document =
            SceneDocument::new("0193a100-1111-7000-8000-000000000251".parse().unwrap());
        document.entities.extend((1..=entity_count).map(|id| {
            SceneEntity::new(
                EntityUuid::try_from_uuid(Uuid::from_u128(id as u128)).unwrap(),
                "",
            )
        }));
        document
    }

    #[test]
    fn flattened_encode_enforces_the_entity_limit() {
        let mut scene = document(MAX_EXPANDED_ENTITIES + 1);
        let schemas = ComponentSchemaCatalog::default();
        assert!(matches!(
            cook_flattened_scene(&scene, &schemas),
            Err(CookSceneError::Length("entity table"))
        ));
        scene.entities.pop();
        let cooked = cook_flattened_scene(&scene, &schemas).unwrap();
        assert_eq!(
            CookedScene::parse(&cooked.bytes).unwrap().entity_count(),
            MAX_EXPANDED_ENTITIES
        );
    }

    #[test]
    fn column_framing_rejects_claims_beyond_the_remaining_product_bytes() {
        let names = Name::type_schema().unwrap();
        let mut column = EncodedColumn::new(&names);
        let mut remaining = wire::COLUMN_HEADER_LEN + wire::COLUMN_ROW_HEADER_LEN + 1;
        column.push(0, &[0], &mut remaining).unwrap();
        assert_eq!(remaining, 0);
        assert!(matches!(
            column.push(1, &[0], &mut remaining),
            Err(CookSceneError::Length("product byte budget"))
        ));
        assert_eq!(column.rows, 1);

        let mut bytes = cook_flattened_scene(&document(1), &ComponentSchemaCatalog::default())
            .unwrap()
            .bytes;
        let size_offset = 32 + 8 + wire::ENTITY_ROW_LEN + wire::COLUMN_HEADER_LEN + 4;
        for size in [2, MAX_NPAK_ENTRY_BYTES as u32 + 1, u32::MAX] {
            bytes[size_offset..size_offset + 4].copy_from_slice(&size.to_le_bytes());
            assert!(matches!(
                CookedScene::parse(&bytes),
                Err(CookedSceneError::Truncated)
            ));
        }
    }
}
