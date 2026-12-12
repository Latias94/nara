use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    rc::Rc,
};

use nara_core::{AssetId, DocumentId, EntityUuid, vfs::VfsPath};
use nara_reflect::{
    ComponentCodecError, ComponentFieldPath, ComponentFieldPathSegment, ComponentSchema,
    ComponentSchemaCatalog, ComponentShapeErrorKind, ComponentTypeId, ComponentValue,
    ComponentValueShape, Schema, validate_component_value,
};

use crate::{
    AnimationTargetBindings, components::AnimationSource,
    prefab_identity::visit_entity_references_mut,
};

#[cfg(feature = "cook")]
use super::address::is_entity_set;
use super::{
    super::{
        PrefabInstance, RawRon, SceneAssetRecord, SceneComponent, SceneDocument,
        SceneDocumentError, SceneEntity, compact::ValueShape,
    },
    DeferredPrefabOverride, EntityIds, ExpandedScene, InstanceEntityIds, MAX_EXPANDED_ENTITIES,
    MAX_PREFAB_DEPTH, PrefabError, PrefabOverrideError, PrefabOverridePath, PrefabProvenance,
    address::{find_schema, nested_shape, split_target},
    child_id, decode_override_value, derive_path,
};

#[cfg(feature = "cook")]
const MAX_BINDING_PATH_BYTES: usize = 8 * 1024 * 1024;

pub(super) fn expand(
    source: &SceneDocument,
    schemas: &ComponentSchemaCatalog,
    mode: Mode,
    #[cfg(feature = "cook")] mount_bindings: Option<&mut TemplateMountBindings>,
    load: impl FnMut(AssetId) -> Result<SceneDocument, PrefabError>,
) -> Result<ExpandedScene, PrefabError> {
    validate_source(source)?;
    #[cfg(feature = "cook")]
    let standalone = mount_bindings.is_some();
    #[cfg(not(feature = "cook"))]
    let standalone = false;
    let mut expansion = Expansion {
        schemas,
        load,
        mode,
        sources: BTreeMap::new(),
        stack: Vec::new(),
        entities: Vec::new(),
        indices: BTreeMap::new(),
        provenance: BTreeMap::new(),
        instance_ids: InstanceEntityIds::default(),
        asset_hints: BTreeMap::new(),
        deferred_overrides: Vec::new(),
        animation_targets: source.valid_animation_targets().into_owned(),
        #[cfg(feature = "cook")]
        mount_bindings,
    };
    expansion.collect_hints(source);
    let outer = Scope {
        document: source.id,
        schemas,
        ids: if standalone {
            BTreeMap::new()
        } else {
            source
                .entities
                .iter()
                .map(|entity| (entity.id, entity.id))
                .collect()
        },
        parent: None,
        assets: &source.assets,
        animation_index: Cell::new(None),
    };
    let mut ordered: Vec<_> = source.entities.iter().collect();
    ordered.sort_unstable_by_key(|entity| entity.id);
    for entity in ordered {
        expansion.entity(entity, entity.id, entity.parent, &outer, None)?;
    }
    expansion.entities.sort_unstable_by_key(|entity| entity.id);
    #[cfg(feature = "cook")]
    if let Some(bindings) = expansion.mount_bindings.as_deref_mut() {
        bindings.canonicalize_sets(source.id, &expansion.entities, schemas)?;
    }
    Ok(ExpandedScene {
        document: SceneDocument {
            id: source.id,
            assets: source.assets.clone(),
            entities: expansion.entities,
            animation_targets: expansion.animation_targets,
        },
        provenance: expansion.provenance,
        asset_hints: expansion.asset_hints,
        deferred_overrides: expansion.deferred_overrides,
        instance_ids: expansion.instance_ids,
        authored_ids: outer.ids.into_keys().collect::<BTreeSet<_>>(),
    })
}

#[cfg(feature = "cook")]
type FieldBindings = BTreeMap<ComponentFieldPath, TemplateEntityBinding>;

#[cfg(feature = "cook")]
pub enum TemplateEntityBinding {
    MountFallback(EntityUuid),
    Unresolved(EntityUuid),
}

#[cfg(feature = "cook")]
#[derive(Default)]
pub struct TemplateMountBindings {
    fields: BTreeMap<EntityUuid, BTreeMap<ComponentTypeId, FieldBindings>>,
    animation: BTreeSet<EntityUuid>,
    path_bytes: usize,
}

#[cfg(feature = "cook")]
impl TemplateMountBindings {
    pub fn entity_fields(
        &self,
        entity: EntityUuid,
    ) -> impl Iterator<
        Item = (
            &ComponentTypeId,
            &BTreeMap<ComponentFieldPath, TemplateEntityBinding>,
        ),
    > {
        self.fields.get(&entity).into_iter().flatten()
    }

    pub fn has_animation_fallback(&self, entity: EntityUuid) -> bool {
        self.animation.contains(&entity)
    }

    fn trace(&mut self, entity: EntityUuid, component: &ComponentTypeId) -> BindingTrace<'_> {
        let fields = self
            .fields
            .entry(entity)
            .or_default()
            .entry(component.clone())
            .or_default();
        BindingTrace {
            fields,
            path_bytes: &mut self.path_bytes,
        }
    }

    fn canonicalize_sets(
        &mut self,
        document: DocumentId,
        entities: &[SceneEntity],
        schemas: &ComponentSchemaCatalog,
    ) -> Result<(), PrefabError> {
        for entity in entities {
            let Some(components) = self.fields.get_mut(&entity.id) else {
                continue;
            };
            for (id, fields) in components
                .iter_mut()
                .filter(|(_, fields)| !fields.is_empty())
            {
                if let Some(schema) = find_schema(schemas, id)
                    && let Some(value) = entity.components.get(id).and_then(SceneComponent::value)
                {
                    canonicalize_set_paths(fields, schema, value).map_err(|source| {
                        PrefabError::invalid_document(
                            document,
                            SceneDocumentError::InvalidComponentValue {
                                entity: entity.id,
                                component: id.clone(),
                                source: source.into(),
                            },
                        )
                    })?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(feature = "cook")]
struct BindingTrace<'a> {
    fields: &'a mut FieldBindings,
    path_bytes: &'a mut usize,
}

#[cfg(feature = "cook")]
impl BindingTrace<'_> {
    fn record(
        &mut self,
        segments: &[ComponentFieldPathSegment],
        binding: TemplateEntityBinding,
    ) -> Result<(), PrefabError> {
        let path = ComponentFieldPath::new(segments.iter().cloned());
        // A set's canonical wire index can have more digits than its authored index.
        let index_growth = 10
            * usize::from(matches!(
                segments.last(),
                Some(ComponentFieldPathSegment::Index(_))
            ));
        let bytes = path.to_string().len() + index_growth;
        if bytes > MAX_BINDING_PATH_BYTES - *self.path_bytes {
            return Err(PrefabError::BindingPathByteLimit {
                limit: MAX_BINDING_PATH_BYTES,
            });
        }
        *self.path_bytes += bytes;
        self.fields.insert(path, binding);
        Ok(())
    }
}

#[cfg(feature = "cook")]
fn canonicalize_set_paths(
    fields: &mut FieldBindings,
    schema: &ComponentSchema,
    value: &ComponentValue,
) -> Result<(), ComponentCodecError> {
    let mut set_indices = BTreeMap::new();
    for (mut path, binding) in std::mem::take(fields) {
        if let Some((ComponentFieldPathSegment::Index(index), parent)) =
            path.segments().split_last()
            && is_entity_set(schema, parent)
        {
            let parent = ComponentFieldPath::new(parent.iter().cloned());
            let indices = match set_indices.entry(parent) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let list = value.get_path(entry.key())?;
                    entry.insert(entity_set_wire_indices(list)?)
                }
            };
            let &wire_index = indices.get(*index as usize).ok_or_else(|| {
                ComponentCodecError::invalid_field(path.to_string(), "an existing set member")
            })?;
            let mut segments = path.into_segments();
            segments.pop();
            segments.push(ComponentFieldPathSegment::index(wire_index));
            path = ComponentFieldPath::new(segments);
        }
        fields.insert(path, binding);
    }
    Ok(())
}

#[cfg(feature = "cook")]
fn entity_set_wire_indices(list: &ComponentValue) -> Result<Vec<u32>, ComponentCodecError> {
    let invalid = || ComponentCodecError::invalid_field("NPRF binding", "a set of entity UUIDs");
    let ComponentValue::List(items) = list else {
        return Err(invalid());
    };
    let mut sorted = items
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let ComponentValue::EntityReference(id) = value else {
                return Err(invalid());
            };
            Ok((*id, index))
        })
        .collect::<Result<Vec<_>, _>>()?;
    // Entity sets use UUID ordering in both the native BTreeSet and dynamic Postcard codec.
    sorted.sort_unstable_by_key(|&(uuid, _)| uuid);
    let mut positions = vec![0; sorted.len()];
    for (wire_index, (_, original_index)) in (0..).zip(sorted) {
        positions[original_index] = wire_index;
    }
    Ok(positions)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Strict,
    Editor,
}

struct Scope<'a> {
    document: DocumentId,
    schemas: &'a ComponentSchemaCatalog,
    ids: EntityIds,
    parent: Option<&'a Scope<'a>>,
    assets: &'a BTreeMap<String, SceneAssetRecord>,
    animation_index: Cell<Option<u32>>,
}

impl Scope<'_> {
    fn resolve(&self, id: EntityUuid) -> Option<EntityUuid> {
        let mut scope = Some(self);
        while let Some(current) = scope {
            if let Some(final_id) = current.ids.get(&id) {
                return Some(*final_id);
            }
            scope = current.parent;
        }
        None
    }

    fn remap(
        &self,
        value: &mut ComponentValue,
        fallback: Option<&Scope<'_>>,
        #[cfg(feature = "cook")] trace: Option<(BindingTrace<'_>, &ComponentFieldPath)>,
    ) -> Result<(), PrefabError> {
        #[cfg(feature = "cook")]
        if let Some((mut trace, prefix)) = trace {
            // Enum variants are one-key maps in ComponentValue. Use the concrete key so
            // a sparse variant edit can replace bindings recorded for that subtree.
            let mut path: Vec<_> = prefix
                .segments()
                .iter()
                .map(|segment| match segment {
                    ComponentFieldPathSegment::Variant(variant) => {
                        ComponentFieldPathSegment::field(variant)
                    }
                    segment => segment.clone(),
                })
                .collect();
            trace
                .fields
                .retain(|key, _| !key.segments().starts_with(&path));
            return remap_with_paths(value, &mut path, &mut |id, path| {
                if let Some(target) = self.resolve(*id) {
                    *id = target;
                } else if let Some(&target) = fallback.and_then(|scope| scope.ids.get(id)) {
                    trace.record(path, TemplateEntityBinding::MountFallback(*id))?;
                    *id = target;
                } else {
                    trace.record(path, TemplateEntityBinding::Unresolved(*id))?;
                }
                Ok(())
            });
        }
        visit_entity_references_mut(value, |id| {
            if let Some(final_id) = self
                .resolve(*id)
                .or_else(|| fallback.and_then(|scope| scope.ids.get(id).copied()))
            {
                *id = final_id;
            }
        });
        Ok(())
    }

    fn component(
        &self,
        entity: EntityUuid,
        id: &ComponentTypeId,
        source: &SceneComponent,
        fallback: Option<&Scope<'_>>,
        #[cfg(feature = "cook")] trace: Option<BindingTrace<'_>>,
    ) -> Result<SceneComponent, PrefabError> {
        let SceneComponent::Known { version, value } = source else {
            return Ok(source.clone());
        };
        let mut value = value.clone();
        if let Some(schema) =
            find_schema(self.schemas, id).filter(|schema| schema.version() == *version)
        {
            value = schema.with_defaults(value).map_err(|source| {
                PrefabError::invalid_document(
                    self.document,
                    SceneDocumentError::InvalidComponentValue {
                        entity,
                        component: id.clone(),
                        source: source.into(),
                    },
                )
            })?;
        }
        #[cfg(feature = "cook")]
        let root = ComponentFieldPath::empty();
        self.remap(
            &mut value,
            fallback,
            #[cfg(feature = "cook")]
            trace.map(|trace| (trace, &root)),
        )?;
        Ok(SceneComponent::known(*version, value))
    }

    fn bind_animation(
        &self,
        targets: &mut AnimationTargetBindings,
        entity: EntityUuid,
        fallback: Option<&Scope<'_>>,
    ) {
        if self.parent.is_none() && fallback.is_none() {
            return;
        }
        let order = std::iter::successors(Some(self), |scope| scope.parent)
            // A final scene UUID already resolves to itself. Keep the scene map when its IDs
            // must take precedence over a mounted prefab's fallback map.
            .filter(|scope| scope.parent.is_some() || fallback.is_some())
            .chain(fallback)
            .filter(|scope| !scope.ids.is_empty())
            .map(|scope| {
                if let Some(index) = scope.animation_index.get() {
                    return index;
                }
                let index = targets.scopes.len() as u32;
                targets.scopes.push(scope.ids.clone());
                scope.animation_index.set(Some(index));
                index
            })
            .collect();
        targets.players.insert(entity, order);
    }
}

#[cfg(feature = "cook")]
fn remap_with_paths(
    value: &mut ComponentValue,
    path: &mut Vec<ComponentFieldPathSegment>,
    remap: &mut impl FnMut(&mut EntityUuid, &[ComponentFieldPathSegment]) -> Result<(), PrefabError>,
) -> Result<(), PrefabError> {
    match value {
        ComponentValue::EntityReference(id) => remap(id, path)?,
        ComponentValue::List(items) => {
            for (index, item) in items.iter_mut().enumerate() {
                path.push(ComponentFieldPathSegment::index(index as u32));
                remap_with_paths(item, path, remap)?;
                path.pop();
            }
        }
        ComponentValue::Map(fields) => {
            for (key, value) in fields {
                path.push(ComponentFieldPathSegment::field(key));
                remap_with_paths(value, path, remap)?;
                path.pop();
            }
        }
        _ => {}
    }
    Ok(())
}

struct Mount {
    id: EntityUuid,
    parent: Option<EntityUuid>,
    provenance: PrefabProvenance,
}

struct PrefabSource {
    document: SceneDocument,
    root: EntityUuid,
}

pub(super) fn prefab_root(
    document: &SceneDocument,
    asset: AssetId,
) -> Result<EntityUuid, PrefabError> {
    let mut roots = document.entities.iter().filter(|row| row.parent.is_none());
    let root = roots.next().map(|row| row.id);
    let remaining = roots.count();
    root.filter(|_| remaining == 0)
        .ok_or(PrefabError::InvalidRootCount {
            asset,
            roots: remaining + usize::from(root.is_some()),
        })
}

struct Expansion<'a, F> {
    schemas: &'a ComponentSchemaCatalog,
    load: F,
    mode: Mode,
    sources: BTreeMap<AssetId, Rc<PrefabSource>>,
    stack: Vec<AssetId>,
    entities: Vec<SceneEntity>,
    indices: BTreeMap<EntityUuid, usize>,
    provenance: BTreeMap<EntityUuid, PrefabProvenance>,
    instance_ids: InstanceEntityIds,
    asset_hints: BTreeMap<AssetId, VfsPath>,
    deferred_overrides: Vec<DeferredPrefabOverride>,
    animation_targets: AnimationTargetBindings,
    #[cfg(feature = "cook")]
    mount_bindings: Option<&'a mut TemplateMountBindings>,
}

impl<F> Expansion<'_, F>
where
    F: FnMut(AssetId) -> Result<SceneDocument, PrefabError>,
{
    fn collect_hints(&mut self, document: &SceneDocument) {
        for asset in document.assets.values() {
            self.asset_hints
                .entry(asset.id)
                .or_insert_with(|| asset.hint.clone());
        }
    }

    fn load(&mut self, asset: AssetId) -> Result<Rc<PrefabSource>, PrefabError> {
        if let Some(source) = self.sources.get(&asset) {
            return Ok(Rc::clone(source));
        }
        let mut document = (self.load)(asset)?;
        document.entities.sort_unstable_by_key(|entity| entity.id);
        validate_source(&document)?;
        if !document.animation_targets.is_empty() {
            return Err(PrefabError::FlattenedPrefab { asset });
        }
        let root = prefab_root(&document, asset)?;
        self.collect_hints(&document);
        let source = Rc::new(PrefabSource { document, root });
        self.sources.insert(asset, Rc::clone(&source));
        Ok(source)
    }

    fn entity(
        &mut self,
        entity: &SceneEntity,
        id: EntityUuid,
        parent: Option<EntityUuid>,
        scope: &Scope<'_>,
        provenance: Option<PrefabProvenance>,
    ) -> Result<(), PrefabError> {
        if let Some(instance) = &entity.prefab {
            let mount = Mount {
                id,
                parent,
                provenance: provenance.unwrap_or_else(|| PrefabProvenance {
                    instance: id,
                    child_path: Vec::new(),
                }),
            };
            if self.stack.contains(&instance.asset) {
                let mut chain = self.stack.clone();
                chain.push(instance.asset);
                return Err(PrefabError::Cycle { chain });
            }
            if self.stack.len() == MAX_PREFAB_DEPTH {
                return Err(PrefabError::DepthLimit {
                    asset: instance.asset,
                    limit: MAX_PREFAB_DEPTH,
                });
            }
            let source = self.load(instance.asset)?;
            self.stack.push(instance.asset);
            let result = self.instance(entity, instance, mount, scope, &source);
            self.stack.pop();
            return result;
        }
        if self.entities.len() == MAX_EXPANDED_ENTITIES {
            return Err(PrefabError::EntityLimit {
                limit: MAX_EXPANDED_ENTITIES,
            });
        }
        if self.indices.insert(id, self.entities.len()).is_some() {
            return Err(PrefabError::EntityCollision { entity: id });
        }
        let components = entity
            .components
            .iter()
            .map(|(component, record)| {
                #[cfg(feature = "cook")]
                let mut fields = FieldBindings::new();
                #[cfg(feature = "cook")]
                let trace = self
                    .mount_bindings
                    .as_deref_mut()
                    .map(|bindings| BindingTrace {
                        fields: &mut fields,
                        path_bytes: &mut bindings.path_bytes,
                    });
                let record = scope.component(
                    entity.id,
                    component,
                    record,
                    None,
                    #[cfg(feature = "cook")]
                    trace,
                )?;
                #[cfg(feature = "cook")]
                if let Some(bindings) = self.mount_bindings.as_deref_mut()
                    && !fields.is_empty()
                {
                    bindings
                        .fields
                        .entry(id)
                        .or_default()
                        .insert(component.clone(), fields);
                }
                Ok((component.clone(), record))
            })
            .collect::<Result<_, PrefabError>>()?;
        if entity
            .components
            .keys()
            .any(|component| component.as_str() == AnimationSource::COMPONENT_ID)
        {
            scope.bind_animation(&mut self.animation_targets, id, None);
        }
        self.entities.push(SceneEntity {
            id,
            name: entity.name.clone(),
            parent,
            components,
            prefab: None,
        });
        if let Some(origin) = provenance {
            self.provenance.insert(id, origin);
        }
        Ok(())
    }

    fn instance(
        &mut self,
        entity: &SceneEntity,
        instance: &PrefabInstance,
        mount: Mount,
        enclosing: &Scope<'_>,
        source: &PrefabSource,
    ) -> Result<(), PrefabError> {
        let mut ids = BTreeMap::new();
        for entity in &source.document.entities {
            let instance_id = if entity.id == source.root {
                mount.id
            } else {
                child_id(mount.id, entity.id).ok_or(PrefabError::InvalidDerivedId {
                    instance: mount.id,
                    child: entity.id,
                })?
            };
            ids.insert(entity.id, instance_id);
        }
        let scope = Scope {
            document: source.document.id,
            schemas: self.schemas,
            ids,
            parent: Some(enclosing),
            assets: &source.document.assets,
            animation_index: Cell::new(None),
        };
        let start = self.entities.len();
        for entity in &source.document.entities {
            let mut provenance = mount.provenance.clone();
            if entity.id != source.root {
                provenance.child_path.push(entity.id);
            }
            let parent = entity
                .parent
                .map_or(mount.parent, |parent| scope.ids.get(&parent).copied());
            self.entity(
                entity,
                scope.ids[&entity.id],
                parent,
                &scope,
                Some(provenance),
            )?;
        }
        let root_index = self.indices[&mount.id];
        let root = &mut self.entities[root_index];
        if !entity.name.is_empty() {
            root.name.clone_from(&entity.name);
        }
        for component in &instance.removed_components {
            root.components.remove(component);
            #[cfg(feature = "cook")]
            if let Some(bindings) = self.mount_bindings.as_deref_mut()
                && let Some(fields) = bindings.fields.get_mut(&mount.id)
            {
                fields.remove(component);
            }
            if component.as_str() == AnimationSource::COMPONENT_ID {
                self.animation_targets.players.remove(&mount.id);
                #[cfg(feature = "cook")]
                if let Some(bindings) = self.mount_bindings.as_deref_mut() {
                    bindings.animation.remove(&mount.id);
                }
            }
        }
        for (component, record) in entity.components.iter().chain(&instance.added_components) {
            if instance.removed_components.contains(component) {
                return Err(PrefabError::AddRemoveConflict {
                    instance: mount.id,
                    component: component.clone(),
                });
            }
            let Entry::Vacant(entry) = root.components.entry(component.clone()) else {
                return Err(PrefabError::DuplicateComponent {
                    instance: mount.id,
                    component: component.clone(),
                });
            };
            #[cfg(feature = "cook")]
            let trace = self
                .mount_bindings
                .as_deref_mut()
                .map(|bindings| bindings.trace(mount.id, component));
            entry.insert(enclosing.component(
                entity.id,
                component,
                record,
                Some(&scope),
                #[cfg(feature = "cook")]
                trace,
            )?);
            if component.as_str() == AnimationSource::COMPONENT_ID {
                enclosing.bind_animation(&mut self.animation_targets, mount.id, Some(&scope));
                #[cfg(feature = "cook")]
                if let Some(bindings) = self.mount_bindings.as_deref_mut() {
                    bindings.animation.insert(mount.id);
                }
            }
        }
        self.overrides(instance, mount.id, start, enclosing, &scope)?;
        self.instance_ids
            .record_completed(mount.id, instance.asset, scope.ids);
        Ok(())
    }

    fn overrides(
        &mut self,
        instance: &PrefabInstance,
        instance_id: EntityUuid,
        start: usize,
        enclosing: &Scope<'_>,
        prefab: &Scope<'_>,
    ) -> Result<(), PrefabError> {
        let mut groups: BTreeMap<(usize, ComponentTypeId), Vec<Override<'_>>> = BTreeMap::new();
        for (address, raw) in &instance.overrides {
            let invalid = |source| override_error(instance_id, address, source);
            let (child_path, tail) = split_target(address).map_err(invalid)?;
            let target = derive_path(instance_id, &child_path)
                .and_then(|target| self.indices.get(&target).copied())
                .filter(|index| *index >= start)
                .ok_or_else(|| invalid(PrefabOverrideError::MissingTarget))?;
            let path = PrefabOverridePath::parse_target(
                child_path,
                tail,
                self.schemas,
                &self.entities[target],
            )
            .map_err(invalid)?;
            groups
                .entry((target, path.component().clone()))
                .or_default()
                .push(Override {
                    address,
                    raw,
                    path,
                    previous: None,
                });
        }

        for ((index, component), mut overrides) in groups {
            overrides.sort_unstable_by(|left, right| {
                left.path
                    .field()
                    .cmp(right.path.field())
                    .then(left.address.cmp(right.address))
            });
            for pair in overrides.windows(2) {
                let [first, second] = pair else { continue };
                if second
                    .path
                    .field()
                    .segments()
                    .starts_with(first.path.field().segments())
                {
                    return Err(override_error(
                        instance_id,
                        second.address,
                        PrefabOverrideError::OverlappingField(first.address.to_owned()),
                    ));
                }
            }
            let Some(first_address) = overrides.first().map(|edit| edit.address) else {
                continue;
            };
            let invalid_component = |source| override_error(instance_id, first_address, source);
            let target = &mut self.entities[index];
            let target_id = target.id;
            let record = target.components.get_mut(&component).ok_or_else(|| {
                invalid_component(PrefabOverrideError::MissingComponent(component.clone()))
            })?;
            let SceneComponent::Known { version, value } = record else {
                if self.mode == Mode::Strict {
                    return Err(invalid_component(PrefabOverrideError::OpaqueComponent(
                        component,
                    )));
                }
                self.deferred_overrides.extend(overrides.iter().map(|edit| {
                    DeferredPrefabOverride {
                        instance: instance_id,
                        target: target_id,
                        address: edit.address.to_owned(),
                        component: component.clone(),
                    }
                }));
                continue;
            };
            let schema = find_schema(self.schemas, &component).ok_or_else(|| {
                invalid_component(PrefabOverrideError::MissingSchema(component.clone()))
            })?;
            if *version != schema.version() {
                return Err(invalid_component(PrefabOverrideError::VersionMismatch {
                    stored: *version,
                    current: schema.version(),
                }));
            }
            for edit in &mut overrides {
                let invalid = |source| override_error(instance_id, edit.address, source);
                let mut replacement =
                    decode_override_value(&edit.path, edit.raw, self.schemas, enclosing.assets)
                        .map_err(invalid)?;
                if let Some(shape) = edit.path.value_shape(self.schemas).map_err(invalid)? {
                    shape.materialize_defaults(&mut replacement);
                }
                #[cfg(feature = "cook")]
                let trace = self
                    .mount_bindings
                    .as_deref_mut()
                    .map(|bindings| (bindings.trace(target_id, &component), edit.path.field()));
                enclosing.remap(
                    &mut replacement,
                    Some(prefab),
                    #[cfg(feature = "cook")]
                    trace,
                )?;
                edit.previous = value
                    .set_path(edit.path.field(), replacement)
                    .map_err(|error| invalid(error.into()))?;
            }
            if let Err(source) = validate_component_value(schema, &*value) {
                if let Some(keys) = conflicting_list_keys(schema, value, &source)
                    && let Some(edit) = overrides
                        .iter()
                        .rev()
                        .find(|edit| keys.iter().any(|key| edit.changed_key(value, key)))
                {
                    return Err(override_error(instance_id, edit.address, source.into()));
                }
                return Err(PrefabError::invalid_document(
                    enclosing.document,
                    SceneDocumentError::InvalidComponentValue {
                        entity: target_id,
                        component,
                        source: source.into(),
                    },
                ));
            }
            if component.as_str() == AnimationSource::COMPONENT_ID {
                enclosing.bind_animation(&mut self.animation_targets, target_id, Some(prefab));
                #[cfg(feature = "cook")]
                if let Some(bindings) = self.mount_bindings.as_deref_mut() {
                    bindings.animation.insert(target_id);
                }
            }
        }
        Ok(())
    }
}

struct Override<'a> {
    address: &'a str,
    raw: &'a RawRon,
    path: PrefabOverridePath,
    previous: Option<ComponentValue>,
}

impl Override<'_> {
    fn changed_key(&self, value: &ComponentValue, key: &ComponentFieldPath) -> bool {
        let Some(relative) = key.segments().strip_prefix(self.path.field().segments()) else {
            return false;
        };
        let relative = ComponentFieldPath::new(relative.iter().cloned());
        self.previous
            .as_ref()
            .and_then(|previous| previous.get_path(&relative).ok())
            != value.get_path(key).ok()
    }
}

fn conflicting_list_keys(
    schema: &ComponentSchema,
    value: &ComponentValue,
    source: &ComponentCodecError,
) -> Option<[ComponentFieldPath; 2]> {
    if !matches!(source, ComponentCodecError::InvalidField { .. }) {
        return None;
    }
    let (field, error) = schema.fields().iter().find_map(|field| {
        let error = field
            .validate_value(value.get_path(field.path()).ok()?)
            .err()?;
        Some((field, error))
    })?;
    if !matches!(error.kind, ComponentShapeErrorKind::DuplicateListKey(_)) {
        return None;
    }
    let (ComponentFieldPathSegment::Index(duplicate), relative) =
        error.path.segments().split_last()?
    else {
        return None;
    };
    let ValueShape::Declared(shape) = nested_shape(field.shape(), relative)? else {
        return None;
    };
    let mut list_shape = shape.as_ref();
    while let ComponentValueShape::Optional { value } = list_shape {
        list_shape = value;
    }
    let ComponentValueShape::KeyedList { item, key } = list_shape else {
        return None;
    };
    let ComponentValueShape::Record { members } = item.as_ref() else {
        return None;
    };
    let member = members
        .iter()
        .find(|member| member.id.as_ref() == Some(key))?;
    let list_path =
        ComponentFieldPath::new(field.path().segments().iter().chain(relative).cloned());
    let ComponentValue::List(items) = value.get_path(&list_path).ok()? else {
        return None;
    };
    let duplicate_index = usize::try_from(*duplicate).ok()?;
    let repeated_key = items.get(duplicate_index)?.get(&member.name)?;
    let first = items
        .iter()
        .take(duplicate_index)
        .position(|item| item.get(&member.name) == Some(repeated_key))?;
    Some([u32::try_from(first).ok()?, *duplicate].map(|index| {
        ComponentFieldPath::new(list_path.segments().iter().cloned().chain([
            ComponentFieldPathSegment::index(index),
            ComponentFieldPathSegment::field(&member.name),
        ]))
    }))
}

fn override_error(instance: EntityUuid, address: &str, source: PrefabOverrideError) -> PrefabError {
    PrefabError::Override {
        instance,
        address: address.to_owned(),
        source,
    }
}

fn validate_source(document: &SceneDocument) -> Result<(), PrefabError> {
    if document.entities.len() > MAX_EXPANDED_ENTITIES {
        return Err(PrefabError::EntityLimit {
            limit: MAX_EXPANDED_ENTITIES,
        });
    }
    document
        .validate()
        .map_err(|source| PrefabError::invalid_document(document.id, source))
}
