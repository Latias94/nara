use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_reflect::{
    ComponentCapability, ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment,
    ComponentPropertyKey, ComponentSchema, ComponentTypeId, ComponentValue, ComponentValueShape,
    KeyedListPatch, validate_component_value,
};
use nara_scene::authoring::{
    OverrideBaseline, PrefabInstance, RawKeyedListPatch, RawRon, SceneAssetRecord, SceneComponent,
    SceneDocument, SceneEntity,
    prefab::{
        ExpandedScene, MAX_PREFAB_VARIANT_DEPTH, PrefabOverrideError, PrefabOverridePath,
        capture_override_baseline, compose_keyed_list_patches, decode_keyed_list_patch,
        decode_override_value, encode_keyed_list_patch, encode_override_value,
        expand_prefab_variant_for_editor, expand_prefabs_for_editor,
    },
};

use super::{EditorError, EditorSession, row_index, row_mut};
use crate::{EditorRegistry, collider};

type Library = BTreeMap<AssetId, SceneDocument>;

/// Target layer in a prefab hierarchy for Apply-to-Source or Revert-to-Layer operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PrefabLayerTarget {
    /// Target the immediate mounted prefab asset or immediate `base_prefab` of a variant.
    Immediate,
    /// Target a specific ancestor prefab asset in the mount/variant inheritance chain.
    Asset(AssetId),
    /// Target the deepest concrete root base prefab declaring the target entity/component.
    RootBase,
}

/// An Inspector action bound to the exact authored override it displayed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefabFieldOverride {
    document: DocumentId,
    asset: AssetId,
    pub instance: EntityUuid,
    pub address: String,
    path: PrefabOverridePath,
    pub raw: RawRon,
}

impl PrefabFieldOverride {
    pub fn path(&self) -> &PrefabOverridePath {
        &self.path
    }

    pub fn includes_geometry(&self) -> bool {
        collider::discriminator(self.path.component(), self.path.field())
    }

    pub fn prefab_id(&self) -> AssetId {
        self.asset
    }
}

#[derive(Debug, Clone)]
pub(super) struct LayerStep {
    pub(super) asset: AssetId,
    pub(super) document_id: DocumentId,
    pub(super) is_variant: bool,
    pub(super) local_entity: EntityUuid,
    pub(super) relative_child_path: Vec<EntityUuid>,
    pub(super) expanded_mount: EntityUuid,
}

pub(super) struct PreparedMultiLayerApply {
    pub(super) target_asset: AssetId,
    pub(super) target_after: SceneDocument,
    pub(super) intermediate_updates: Vec<(AssetId, DocumentId, SceneDocument)>,
    pub(super) consumer_after: SceneDocument,
    pub(super) path: PrefabOverridePath,
    pub(super) target_source: Vec<(AssetId, DocumentId, EntityUuid)>,
    pub(super) expected: ComponentValue,
}

impl EditorSession {
    pub fn prefab_sources(&self) -> &BTreeMap<AssetId, SceneDocument> {
        &self.prefabs
    }

    pub fn is_inherited_entity(&self, entity: EntityUuid) -> bool {
        if let Some(variant) = &self.document.scene.variant {
            return !variant.added_children.iter().any(|row| row.id == entity);
        }
        self.projection
            .expanded()
            .and_then(|scene| scene.provenance.get(&entity))
            .is_some_and(|origin| !origin.child_path.is_empty())
    }

    pub fn prefab_overrides(&self, entity: EntityUuid) -> Vec<PrefabFieldOverride> {
        let Some(expanded) = self.projection.expanded() else {
            return Vec::new();
        };
        if let Some(variant) = &self.document.scene.variant {
            let root = resolved_root_for_variant(&self.document.scene, &self.prefabs);
            let Some(root) = root else {
                return Vec::new();
            };
            let target_child_path = variant_relative_path(expanded, root, entity);
            return variant
                .overrides
                .iter()
                .filter_map(|(address, raw)| {
                    let path = parse_variant_override_path(
                        &self.document.scene,
                        expanded,
                        root,
                        address,
                        self.registry.catalog(),
                    )
                    .ok()?;
                    (path.child_path() == target_child_path.as_slice()).then(|| {
                        PrefabFieldOverride {
                            document: self.document.scene.id,
                            asset: variant.base_prefab,
                            instance: root,
                            address: address.clone(),
                            path,
                            raw: raw.clone(),
                        }
                    })
                })
                .collect();
        }
        let Some(origin) = expanded.provenance.get(&entity) else {
            return Vec::new();
        };
        let Some(instance) =
            row(&self.document.scene, origin.instance).and_then(|row| row.prefab.as_ref())
        else {
            return Vec::new();
        };
        instance
            .overrides
            .iter()
            .filter_map(|(address, raw)| {
                let path = expanded
                    .parse_override(origin.instance, address, self.registry.catalog())
                    .ok()?;
                (path.child_path() == origin.child_path).then(|| PrefabFieldOverride {
                    document: self.document.scene.id,
                    asset: instance.asset,
                    instance: origin.instance,
                    address: address.clone(),
                    path,
                    raw: raw.clone(),
                })
            })
            .collect()
    }

    pub fn can_apply_to_prefab(&self, edit: &PrefabFieldOverride) -> bool {
        !self.gesture_active() && self.editable_override(edit).is_ok()
    }

    pub(super) fn editable_override(
        &self,
        edit: &PrefabFieldOverride,
    ) -> Result<PrefabOverridePath, EditorError> {
        matching_override(&self.document.scene, edit)?;
        let expanded = self
            .projection
            .expanded()
            .ok_or(EditorError::StalePrefabOverride)?;
        let path = if self.document.scene.variant.is_some() {
            parse_variant_override_path(
                &self.document.scene,
                expanded,
                edit.instance,
                &edit.address,
                self.registry.catalog(),
            )?
        } else {
            expanded.parse_override(edit.instance, &edit.address, self.registry.catalog())?
        };
        check_editable_field(self.registry.editable(path.component())?, path.field())?;
        resolve_consumer_value(
            &self.document.scene,
            expanded,
            edit.instance,
            &path,
            self.registry.catalog(),
        )?;
        Ok(path)
    }

    pub(super) fn prepare_override_to_layer(
        &self,
        edit: &PrefabFieldOverride,
        layer_target: PrefabLayerTarget,
    ) -> Result<PreparedMultiLayerApply, EditorError> {
        let path = self.editable_override(edit)?;
        let schema = self.registry.editable(path.component())?;
        matching_override(&self.document.scene, edit)?;
        let expanded = self
            .projection
            .expanded()
            .ok_or(EditorError::StalePrefabOverride)?;
        let catalog = self.registry.catalog();

        let chain = resolve_layer_chain(
            &self.document.scene,
            expanded,
            &self.prefabs,
            edit.instance,
            edit.asset,
            &path,
        )?;
        let target_index = match layer_target {
            PrefabLayerTarget::Immediate => 0,
            PrefabLayerTarget::RootBase => chain.len().saturating_sub(1),
            PrefabLayerTarget::Asset(target_asset) => chain
                .iter()
                .position(|step| step.asset == target_asset)
                .ok_or(EditorError::MissingPrefab(target_asset))?,
        };
        let target_step = &chain[target_index];
        let target_asset = target_step.asset;
        let original = self
            .prefabs
            .get(&target_asset)
            .ok_or(EditorError::MissingPrefab(target_asset))?;
        let effective = resolve_consumer_value(
            &self.document.scene,
            expanded,
            edit.instance,
            &path,
            catalog,
        )?;
        let mut value = effective.clone();

        let mut upstream = original.clone();

        // Find the outermost asset mounted at `target_step.expanded_mount` (may be a variant of
        // `target_asset`, in which case base entities share UUIDs with `target_asset`).
        let outermost_mount_asset = chain
            .iter()
            .find(|step| step.expanded_mount == target_step.expanded_mount)
            .map(|step| step.asset)
            .unwrap_or(target_asset);
        let upstream_concrete_rows: BTreeSet<EntityUuid> =
            effective_local_entity_ids(target_asset, &self.prefabs);

        // Reverse-map EntityRefs upward into `target_asset`'s namespace. Reject any reference to a
        // consumer-private entity or intermediate variant-added entity that cannot be represented
        // in `target_asset`.
        let nested_instance_for_remap = if !target_step.is_variant {
            let target_row = row(&upstream, target_step.local_entity);
            let nested_expanded =
                if target_step.relative_child_path.first() == Some(&target_step.local_entity) {
                    expanded.resolve_target(edit.instance, &path.child_path()[..1])
                } else {
                    expanded.resolve_target(edit.instance, &[])
                };
            target_row
                .and_then(|r| r.prefab.as_ref())
                .zip(nested_expanded)
                .map(|(inst, row)| (inst.asset, row.id))
        } else {
            None
        };

        remap_references(&mut value, &mut |reference| {
            if let Some(local) = expanded.local_entity_reference_in(
                target_step.expanded_mount,
                target_asset,
                reference,
            ) {
                return Ok(local);
            }
            if outermost_mount_asset != target_asset
                && let Some(local) = expanded.local_entity_reference_in(
                    target_step.expanded_mount,
                    outermost_mount_asset,
                    reference,
                )
                && upstream_concrete_rows.contains(&local)
            {
                return Ok(local);
            }
            if let Some(local) = nested_instance_for_remap.and_then(|(asset, inst)| {
                expanded.local_entity_reference_in(inst, asset, reference)
            }) {
                return Ok(local);
            }
            // Reject any generated entity from ANY prefab mount (same mount or sibling mount)
            // that could not be remapped into `target_asset`, or any entity colliding with an
            // upstream local UUID.
            if expanded.provenance.contains_key(&reference)
                || upstream_concrete_rows.contains(&reference)
            {
                return Err(EditorError::PrefabReferenceScope(reference));
            }
            // Also reject references to private scene-authored entities (outside the target
            // prefab's own hierarchy, which was already remapped above) when applying upward.
            if self
                .document
                .scene
                .entities
                .iter()
                .any(|r| r.id == reference)
                && self.document.scene.variant.is_none()
            {
                return Err(EditorError::PrefabReferenceScope(reference));
            }
            if self
                .document
                .scene
                .variant
                .as_ref()
                .is_some_and(|v| v.added_children.iter().any(|r| r.id == reference))
            {
                return Err(EditorError::PrefabReferenceScope(reference));
            }
            Ok(reference)
        })?;

        let shape = path.value_shape(catalog)?;
        copy_asset_aliases(
            &mut upstream,
            &self.document.scene,
            &value,
            shape.as_deref(),
        );

        // Apply the value into `upstream` (handles both concrete prefabs and PrefabVariants!).
        if upstream.variant.is_some() {
            apply_value_to_variant(
                &mut upstream,
                &self.prefabs,
                &self.registry,
                &target_step.relative_child_path,
                schema,
                path.field(),
                &value,
                edit.includes_geometry()
                    .then(|| {
                        applied_value_with_catalog(
                            &self.document.scene,
                            expanded,
                            edit.instance,
                            &path,
                            catalog,
                        )
                        .ok()
                    })
                    .flatten()
                    .as_ref(),
            )?;
        } else {
            let upstream_entity = target_step.local_entity;
            let nested_path: &[EntityUuid] =
                if target_step.relative_child_path.first() == Some(&upstream_entity) {
                    &target_step.relative_child_path[1..]
                } else {
                    &target_step.relative_child_path
                };
            let target = row(&upstream, upstream_entity)
                .ok_or(EditorError::MissingEntity(upstream_entity))?;
            let use_nested_override = target.prefab.is_some()
                && (!nested_path.is_empty() || !has_local_component(target, path.component()));

            if collider::is_collider(schema.id()) {
                let projection = expand(&upstream, &self.prefabs, &self.registry)?;
                let target_row_proj = if use_nested_override {
                    projection
                        .as_ref()
                        .and_then(|p| p.resolve_target(upstream_entity, nested_path))
                        .ok_or(EditorError::StalePrefabOverride)?
                } else if nested_path.is_empty() {
                    target_row(&upstream, projection.as_deref(), upstream_entity)?
                } else {
                    return Err(EditorError::InheritedPrefabChild);
                };
                let entity = target_row_proj.id;
                let source = target_row_proj
                    .components
                    .get(schema.id())
                    .ok_or(EditorError::StalePrefabOverride)?;
                let mut next = known(schema.id(), source, schema)?.clone();
                let instance_value = resolve_consumer_entity(
                    &self.document.scene,
                    expanded,
                    edit.instance,
                    path.child_path(),
                )
                .and_then(|row| row.components.get(schema.id()))
                .and_then(SceneComponent::value)
                .ok_or(EditorError::StalePrefabOverride)?;
                if collider::mesh_slot(schema.id(), path.field())
                    && !crate::ColliderProduct::for_value(&next)
                        .zip(crate::ColliderProduct::for_value(instance_value))
                        .is_some_and(|(required, provided)| required.accepts(provided))
                {
                    return Err(nara_reflect::ComponentCodecError::invalid_field("mesh", "a product compatible with the prefab shape. Apply the shape and geometry together").into());
                }
                for (name, v) in collider::companions(&next, schema.id(), path.field(), &value)? {
                    next.set_path_with_schema(&ComponentFieldPath::from_fields([name]), v, schema)?;
                }
                next.set_path_with_schema(path.field(), value.clone(), schema)?;
                if collider::discriminator(schema.id(), path.field()) {
                    let geometry = collider::geometry(schema.id(), instance_value);
                    for (name, v) in geometry.as_map().expect("collider record") {
                        let field = ComponentFieldPath::from_fields([name.as_str()]);
                        check_editable_field(schema, &field)?;
                        let shape = schema
                            .fields()
                            .iter()
                            .find(|f| f.path() == &field)
                            .map(|f| f.shape());
                        copy_asset_aliases(&mut upstream, &self.document.scene, v, shape);
                        next.set_path_with_schema(&field, v.clone(), schema)?;
                    }
                }
                validate_component_value(schema, &next)?;
                super::edits::validate_compact_assets(schema, &next)?;
                collider::validate(schema.id(), &next)?;
                set_component(
                    &mut upstream,
                    &self.prefabs,
                    &self.registry,
                    projection.as_ref(),
                    entity,
                    schema.id(),
                    &SceneComponent::known(schema.version(), next),
                )?;
            } else if use_nested_override {
                let projected = expand(&upstream, &self.prefabs, &self.registry)?
                    .ok_or(EditorError::NotPrefabInstance(upstream_entity))?;
                let nested = PrefabOverridePath::new(
                    nested_path.iter().copied(),
                    path.component().clone(),
                    path.field().clone(),
                )?;
                write_override(
                    &mut upstream,
                    upstream_entity,
                    &nested,
                    &projected,
                    &self.registry,
                    &value,
                )?;
            } else {
                if !nested_path.is_empty() {
                    return Err(EditorError::InheritedPrefabChild);
                }
                let target = row_mut(&mut upstream, upstream_entity)?;
                let records = match &mut target.prefab {
                    Some(instance) if instance.added_components.contains_key(path.component()) => {
                        &mut instance.added_components
                    }
                    _ => &mut target.components,
                };
                set_record_field(records, schema, upstream_entity, path.field(), &value)?;
            }
        }

        // Clear shadowed overrides in every intermediate layer between `consumer` and `target_step`.
        let mut intermediate_updates = Vec::new();
        let mut library = self.prefabs.clone();
        library.insert(target_asset, upstream.clone());
        for step in chain[..target_index].iter().rev() {
            let Some(inter_orig) = self.prefabs.get(&step.asset) else {
                return Err(EditorError::MissingPrefab(step.asset));
            };
            let mut inter_next = inter_orig.clone();
            let cleared = clear_shadowed_override_in_layer(
                &mut inter_next,
                step,
                &path,
                &library,
                &self.registry,
            )?;
            if cleared {
                inter_next.validate()?;
                library.insert(step.asset, inter_next.clone());
                intermediate_updates.push((step.asset, step.document_id, inter_next));
            }
        }
        intermediate_updates.reverse();

        // Clear the applied override in the consumer document.
        let mut after = self.document.scene.clone();
        clear_applied_overrides(&mut after, edit, &self.registry, expanded)?;
        upstream.validate()?;
        let preview = expand(&after, &library, &self.registry)?;
        let expected = applied_value_with_catalog(
            &self.document.scene,
            expanded,
            edit.instance,
            &path,
            catalog,
        )?;
        let observed = applied_value_with_catalog(
            &after,
            preview.as_deref().ok_or(EditorError::StalePrefabOverride)?,
            edit.instance,
            &path,
            catalog,
        )?;
        if observed != expected {
            return Err(EditorError::PrefabApplyChangedValue);
        }
        let target_source = chain
            .into_iter()
            .map(|step| (step.asset, step.document_id, step.local_entity))
            .collect();
        Ok(PreparedMultiLayerApply {
            target_asset,
            target_after: upstream,
            intermediate_updates,
            consumer_after: after,
            path,
            target_source,
            expected,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_value_to_variant(
    doc: &mut SceneDocument,
    prefabs: &Library,
    registry: &EditorRegistry,
    relative_child_path: &[EntityUuid],
    schema: &ComponentSchema,
    field: &ComponentFieldPath,
    value: &ComponentValue,
    collider_geometry: Option<&ComponentValue>,
) -> Result<(), EditorError> {
    let catalog = registry.catalog();
    let variant_base_asset = doc
        .variant
        .as_ref()
        .ok_or(EditorError::StalePrefabOverride)?
        .base_prefab;
    // If targeting an entity added directly inside this variant's `added_children`, edit it directly
    // when it is not forwarding into a nested mount.
    if let [first] = relative_child_path
        && let Some(variant) = doc.variant.as_mut()
        && let Some(added) = variant.added_children.iter_mut().find(|r| r.id == *first)
        && has_local_component(added, schema.id())
    {
        let records = match &mut added.prefab {
            Some(inst) if inst.added_components.contains_key(schema.id()) => {
                &mut inst.added_components
            }
            _ => &mut added.components,
        };
        return set_record_field(records, schema, *first, field, value);
    }

    let current_expanded = expand(doc, prefabs, registry)?;
    let current_target = current_expanded
        .as_deref()
        .and_then(|exp| {
            let root = exp
                .document
                .entities
                .iter()
                .find(|r| r.parent.is_none())?
                .id;
            resolve_variant_expanded_entity(exp, root, relative_child_path).cloned()
        })
        .or_else(|| {
            prefabs.get(&variant_base_asset).and_then(|base_doc| {
                let base_exp = expand(base_doc, prefabs, registry).ok().flatten();
                let view = base_exp.as_deref().map(|e| &e.document).unwrap_or(base_doc);
                find_entity_for_relative_path(view, relative_child_path).cloned()
            })
        });

    let override_path = PrefabOverridePath::new(
        relative_child_path.iter().copied(),
        schema.id().clone(),
        field.clone(),
    )?;
    let assets = doc.assets.clone();
    let variant = doc
        .variant
        .as_mut()
        .ok_or(EditorError::StalePrefabOverride)?;
    write_override_into_maps(
        &mut variant.overrides,
        &mut variant.override_baselines,
        &mut variant.keyed_list_patches,
        current_target.as_ref(),
        |addr| PrefabOverridePath::parse(addr, catalog),
        &override_path,
        value,
        catalog,
        &assets,
    )?;

    if let Some(geometry) = collider_geometry
        && let Some(fields) = geometry.as_map()
    {
        for (name, v) in fields {
            let geom_field = ComponentFieldPath::from_fields([name.as_str()]);
            let geom_path = PrefabOverridePath::new(
                relative_child_path.iter().copied(),
                schema.id().clone(),
                geom_field,
            )?;
            write_override_into_maps(
                &mut variant.overrides,
                &mut variant.override_baselines,
                &mut variant.keyed_list_patches,
                current_target.as_ref(),
                |addr| PrefabOverridePath::parse(addr, catalog),
                &geom_path,
                v,
                catalog,
                &assets,
            )?;
        }
    }
    Ok(())
}

fn find_entity_for_relative_path<'a>(
    doc: &'a SceneDocument,
    relative_child_path: &[EntityUuid],
) -> Option<&'a SceneEntity> {
    match relative_child_path {
        [] => doc.entities.iter().find(|r| r.parent.is_none()),
        [id] => doc.entities.iter().find(|r| r.id == *id),
        _ => None,
    }
}

fn clear_shadowed_override_in_layer(
    doc: &mut SceneDocument,
    step: &LayerStep,
    applied_path: &PrefabOverridePath,
    library: &Library,
    registry: &EditorRegistry,
) -> Result<bool, EditorError> {
    let catalog = registry.catalog();
    let delegated_root = doc.variant.as_ref().and_then(|_| {
        let mut visited = BTreeSet::new();
        let mut current = doc as &SceneDocument;
        let mut depth = 0;
        while let Some(variant) = &current.variant {
            if depth >= MAX_PREFAB_VARIANT_DEPTH || !visited.insert(variant.base_prefab) {
                return None;
            }
            depth += 1;
            current = library.get(&variant.base_prefab)?;
        }
        current
            .entities
            .iter()
            .find(|row| row.parent.is_none() && row.prefab.is_some())
            .map(|row| row.id)
    });
    fn normalize_child_path(
        cp: &[EntityUuid],
        delegated_root: Option<EntityUuid>,
    ) -> &[EntityUuid] {
        if let Some(root) = delegated_root
            && let Some(stripped) = cp.strip_prefix(&[root])
        {
            return stripped;
        }
        cp
    }
    let matches_target = |address: &str, expected_child_path: &[EntityUuid]| {
        PrefabOverridePath::parse(address, catalog).is_ok_and(|existing| {
            normalize_child_path(existing.child_path(), delegated_root)
                == normalize_child_path(expected_child_path, delegated_root)
                && existing.component() == applied_path.component()
                && (existing
                    .field()
                    .segments()
                    .starts_with(applied_path.field().segments())
                    || applied_path
                        .field()
                        .segments()
                        .starts_with(existing.field().segments())
                        && existing.field() == applied_path.field())
        })
    };
    if let Some(variant) = doc.variant.as_mut() {
        let before_len = variant.overrides.len();
        let before_base = variant.override_baselines.len();
        let removed_keys: Vec<String> = variant
            .overrides
            .keys()
            .filter(|addr| matches_target(addr, &step.relative_child_path))
            .cloned()
            .collect();
        for key in &removed_keys {
            variant.overrides.remove(key);
            variant.override_baselines.remove(key);
        }
        return Ok(variant.overrides.len() != before_len
            || variant.override_baselines.len() != before_base);
    }
    if let Ok(row) = row_mut(doc, step.local_entity)
        && let Some(mount) = row.prefab.as_mut()
    {
        let sub_path: &[EntityUuid] =
            if step.relative_child_path.first() == Some(&step.local_entity) {
                &step.relative_child_path[1..]
            } else {
                &step.relative_child_path
            };
        let before_len = mount.overrides.len();
        let before_base = mount.override_baselines.len();
        let removed_keys: Vec<String> = mount
            .overrides
            .keys()
            .filter(|addr| matches_target(addr, sub_path))
            .cloned()
            .collect();
        for key in &removed_keys {
            mount.overrides.remove(key);
            mount.override_baselines.remove(key);
        }
        return Ok(
            mount.overrides.len() != before_len || mount.override_baselines.len() != before_base
        );
    }
    Ok(false)
}

fn effective_local_entity_ids(asset: AssetId, library: &Library) -> BTreeSet<EntityUuid> {
    let mut visited = BTreeSet::from([asset]);
    let mut layers = Vec::new();
    let mut current = match library.get(&asset) {
        Some(doc) => doc,
        None => return BTreeSet::new(),
    };
    while let Some(variant) = &current.variant {
        if layers.len() >= MAX_PREFAB_VARIANT_DEPTH || !visited.insert(variant.base_prefab) {
            return BTreeSet::new();
        }
        layers.push(variant);
        current = match library.get(&variant.base_prefab) {
            Some(doc) => doc,
            None => return BTreeSet::new(),
        };
    }
    let mut ids: BTreeSet<EntityUuid> = current.entities.iter().map(|r| r.id).collect();
    for variant in layers.into_iter().rev() {
        for removed in &variant.removed_children {
            ids.remove(removed);
        }
        for added in &variant.added_children {
            ids.insert(added.id);
        }
    }
    ids
}

fn resolved_root_for_variant(scene: &SceneDocument, library: &Library) -> Option<EntityUuid> {
    let mut visited = BTreeSet::new();
    let mut current = scene;
    let mut depth = 0;
    while let Some(variant) = &current.variant {
        if depth >= MAX_PREFAB_VARIANT_DEPTH || !visited.insert(variant.base_prefab) {
            return None;
        }
        depth += 1;
        current = library.get(&variant.base_prefab)?;
    }
    current
        .entities
        .iter()
        .find(|row| row.parent.is_none())
        .map(|row| row.id)
}

fn parse_variant_override_path(
    _scene: &SceneDocument,
    expanded: &ExpandedScene,
    root: EntityUuid,
    address: &str,
    catalog: &nara_reflect::ComponentSchemaCatalog,
) -> Result<PrefabOverridePath, EditorError> {
    let parsed = PrefabOverridePath::parse(address, catalog)?;
    if resolve_variant_expanded_entity(expanded, root, parsed.child_path()).is_none() {
        return Err(EditorError::StalePrefabOverride);
    }
    Ok(parsed)
}

fn resolve_variant_expanded_entity<'a>(
    expanded: &'a ExpandedScene,
    root: EntityUuid,
    child_path: &[EntityUuid],
) -> Option<&'a SceneEntity> {
    match child_path {
        [] => row(&expanded.document, root),
        [first] => row(&expanded.document, *first),
        [mount, rest @ ..] => expanded.resolve_target(*mount, rest),
    }
}

fn resolve_consumer_entity<'a>(
    scene: &SceneDocument,
    expanded: &'a ExpandedScene,
    instance: EntityUuid,
    child_path: &[EntityUuid],
) -> Option<&'a SceneEntity> {
    if scene.variant.is_some() {
        resolve_variant_expanded_entity(expanded, instance, child_path)
    } else {
        expanded.resolve_target(instance, child_path)
    }
}

pub(super) fn resolve_consumer_value(
    scene: &SceneDocument,
    expanded: &ExpandedScene,
    instance: EntityUuid,
    path: &PrefabOverridePath,
    catalog: &nara_reflect::ComponentSchemaCatalog,
) -> Result<ComponentValue, EditorError> {
    if scene.variant.is_some() {
        let target = resolve_variant_expanded_entity(expanded, instance, path.child_path())
            .ok_or(EditorError::StalePrefabOverride)?;
        let record = target
            .components
            .get(path.component())
            .ok_or(EditorError::StalePrefabOverride)?;
        let value = record.value().ok_or(EditorError::StalePrefabOverride)?;
        let schema = catalog
            .components()
            .iter()
            .find(|s| s.id() == path.component());
        return Ok(if let Some(schema) = schema {
            value.read_path_with_schema(path.field(), schema)?
        } else {
            value.read_path(path.field())?
        });
    }
    Ok(expanded.resolve_override_with_schema(instance, path, catalog)?)
}

fn target_row<'a>(
    scene: &'a SceneDocument,
    projection: Option<&'a ExpandedScene>,
    entity: EntityUuid,
) -> Result<&'a SceneEntity, EditorError> {
    row(projection.map_or(scene, |p| &p.document), entity).ok_or(EditorError::MissingEntity(entity))
}

/// History replay and save ordering must compare the same values as Apply.
pub(super) fn applied_value_with_catalog(
    scene: &SceneDocument,
    expanded: &ExpandedScene,
    instance: EntityUuid,
    path: &PrefabOverridePath,
    catalog: &nara_reflect::ComponentSchemaCatalog,
) -> Result<ComponentValue, EditorError> {
    if collider::discriminator(path.component(), path.field()) {
        let record = resolve_consumer_entity(scene, expanded, instance, path.child_path())
            .and_then(|r| r.components.get(path.component()))
            .and_then(SceneComponent::value)
            .ok_or(EditorError::StalePrefabOverride)?;
        return Ok(collider::geometry(path.component(), record));
    }
    resolve_consumer_value(scene, expanded, instance, path, catalog)
}

pub(super) fn resolve_layer_chain(
    consumer_scene: &SceneDocument,
    _expanded: &ExpandedScene,
    library: &Library,
    instance: EntityUuid,
    mut asset: AssetId,
    path: &PrefabOverridePath,
) -> Result<Vec<LayerStep>, EditorError> {
    let mut relative_child_path = path.child_path().to_vec();
    let mut expanded_mount = instance;
    let mut chain = Vec::new();
    let mut visited = BTreeSet::new();

    loop {
        if !visited.insert(asset) || chain.len() >= MAX_PREFAB_VARIANT_DEPTH + 16 {
            return Err(EditorError::PrefabApplyTargetChanged);
        }
        let document = library
            .get(&asset)
            .ok_or(EditorError::MissingPrefab(asset))?;

        if let Some(variant) = &document.variant {
            // Variant edges do NOT consume `child:` segments unless targeting an entity added
            // directly in this variant's `added_children`.
            if let Some(&first) = relative_child_path.first()
                && let Some(added) = variant.added_children.iter().find(|r| r.id == first)
            {
                chain.push(LayerStep {
                    asset,
                    document_id: document.id,
                    is_variant: true,
                    local_entity: added.id,
                    relative_child_path: relative_child_path.clone(),
                    expanded_mount,
                });
                if let Some(nested) = &added.prefab
                    && (relative_child_path.len() > 1
                        || !has_local_component(added, path.component()))
                {
                    let next_mount =
                        if consumer_scene.variant.is_some() && expanded_mount == instance {
                            added.id
                        } else {
                            nara_scene::authoring::prefab::child_id(expanded_mount, added.id)
                                .ok_or(EditorError::PrefabApplyTargetChanged)?
                        };
                    relative_child_path.remove(0);
                    expanded_mount = next_mount;
                    asset = nested.asset;
                    continue;
                }
                if relative_child_path.len() == 1 && has_local_component(added, path.component()) {
                    return Ok(chain);
                }
                return Err(EditorError::PrefabApplyTargetChanged);
            }

            let variant_root = resolved_root_for_variant(document, library)
                .ok_or(EditorError::PrefabApplyTargetChanged)?;
            let local_entity = relative_child_path.first().copied().unwrap_or(variant_root);
            chain.push(LayerStep {
                asset,
                document_id: document.id,
                is_variant: true,
                local_entity,
                relative_child_path: relative_child_path.clone(),
                expanded_mount,
            });
            asset = variant.base_prefab;
            continue;
        }

        let root = document
            .entities
            .iter()
            .find(|r| r.parent.is_none())
            .map(|r| r.id)
            .ok_or(EditorError::PrefabApplyTargetChanged)?;
        let (entity, consumed_segment) = if let Some(&child) = relative_child_path.first()
            && let Some(entity) = row(document, child)
            && (child != root || entity.prefab.is_some())
        {
            (entity, true)
        } else {
            (
                row(document, root).ok_or(EditorError::MissingEntity(root))?,
                false,
            )
        };
        chain.push(LayerStep {
            asset,
            document_id: document.id,
            is_variant: false,
            local_entity: entity.id,
            relative_child_path: relative_child_path.clone(),
            expanded_mount,
        });
        let remaining_after = if consumed_segment {
            &relative_child_path[1..]
        } else {
            &relative_child_path[..]
        };
        if let Some(nested) = &entity.prefab
            && (!remaining_after.is_empty() || !has_local_component(entity, path.component()))
        {
            if consumed_segment {
                if entity.id != root {
                    expanded_mount =
                        if consumer_scene.variant.is_some() && expanded_mount == instance {
                            entity.id
                        } else {
                            nara_scene::authoring::prefab::child_id(expanded_mount, entity.id)
                                .ok_or(EditorError::PrefabApplyTargetChanged)?
                        };
                }
                relative_child_path.remove(0);
            }
            asset = nested.asset;
        } else if remaining_after.is_empty() && has_local_component(entity, path.component()) {
            return Ok(chain);
        } else {
            return Err(EditorError::PrefabApplyTargetChanged);
        }
    }
}

pub(super) fn override_source_path(
    consumer_scene: &SceneDocument,
    expanded: &ExpandedScene,
    library: &Library,
    instance: EntityUuid,
    asset: AssetId,
    path: &PrefabOverridePath,
) -> Result<Vec<(AssetId, DocumentId, EntityUuid)>, EditorError> {
    Ok(
        resolve_layer_chain(consumer_scene, expanded, library, instance, asset, path)?
            .into_iter()
            .map(|step| (step.asset, step.document_id, step.local_entity))
            .collect(),
    )
}

fn has_local_component(entity: &SceneEntity, component: &ComponentTypeId) -> bool {
    entity.components.contains_key(component)
        || entity
            .prefab
            .as_ref()
            .is_some_and(|mount| mount.added_components.contains_key(component))
}

pub(super) fn expand(
    scene: &SceneDocument,
    prefabs: &Library,
    registry: &EditorRegistry,
) -> Result<Option<Arc<ExpandedScene>>, EditorError> {
    let self_asset = prefabs
        .iter()
        .find(|(_, doc)| doc.id == scene.id)
        .map(|(&asset, _)| asset);
    expand_with_asset(scene, self_asset, prefabs, registry)
}

pub(super) fn expand_with_asset(
    scene: &SceneDocument,
    self_asset: Option<AssetId>,
    prefabs: &Library,
    registry: &EditorRegistry,
) -> Result<Option<Arc<ExpandedScene>>, EditorError> {
    expand_resolving_for_asset(scene, self_asset, registry, |asset| prefabs.get(&asset))
}

pub(super) fn expand_resolving<'a>(
    scene: &SceneDocument,
    registry: &EditorRegistry,
    load: impl FnMut(AssetId) -> Option<&'a SceneDocument>,
) -> Result<Option<Arc<ExpandedScene>>, EditorError> {
    expand_resolving_for_asset(scene, None, registry, load)
}

pub(super) fn expand_resolving_for_asset<'a>(
    scene: &SceneDocument,
    self_asset: Option<AssetId>,
    registry: &EditorRegistry,
    mut load: impl FnMut(AssetId) -> Option<&'a SceneDocument>,
) -> Result<Option<Arc<ExpandedScene>>, EditorError> {
    if scene.variant.is_some() {
        let variant_asset = self_asset
            .or_else(|| AssetId::try_from_uuid(scene.id.as_uuid()).ok())
            .ok_or(EditorError::StalePrefabOverride)?;
        let expanded =
            expand_prefab_variant_for_editor(variant_asset, scene, registry.catalog(), |asset| {
                load(asset)
                    .cloned()
                    .ok_or(EditorError::MissingPrefab(asset))
            })?;
        super::validate_domains(&expanded.document, registry.catalog())?;
        return Ok(Some(Arc::new(expanded)));
    }
    if !scene.entities.iter().any(|row| row.prefab.is_some()) {
        super::validate_domains(scene, registry.catalog())?;
        return Ok(None);
    }
    let scene = expand_prefabs_for_editor(scene, registry.catalog(), |asset| {
        load(asset)
            .cloned()
            .ok_or(EditorError::MissingPrefab(asset))
    })?;
    super::validate_domains(&scene.document, registry.catalog())?;
    Ok(Some(Arc::new(scene)))
}

pub(super) fn declare_asset(
    assets: &mut BTreeMap<String, SceneAssetRecord>,
    asset: SceneAssetRecord,
) {
    if assets.values().any(|entry| entry.id == asset.id) {
        return;
    }
    let filename = asset.hint.as_str().rsplit('/').next().unwrap_or("asset");
    let base = filename
        .split_once('.')
        .map_or(filename, |(stem, _)| stem)
        .replace(|c: char| !c.is_ascii_alphanumeric() && c != '_', "_");
    let base = if base.is_empty() { "asset" } else { &base };
    let mut key = base.to_owned();
    let mut suffix = 2;
    while assets.contains_key(&key) {
        key = format!("{base}_{suffix}");
        suffix += 1;
    }
    assets.insert(key, asset);
}

pub(super) fn known<'a>(
    component: &ComponentTypeId,
    record: &'a SceneComponent,
    schema: &ComponentSchema,
) -> Result<&'a ComponentValue, EditorError> {
    record
        .value()
        .filter(|_| record.version() == schema.version())
        .ok_or_else(|| EditorError::ReadOnlyComponent(component.clone()))
}

/// Checks the schema access policy for an authoring field path.
pub fn check_editable_field(
    schema: &ComponentSchema,
    path: &ComponentFieldPath,
) -> Result<(), EditorError> {
    let permitted = schema
        .fields()
        .iter()
        .filter(|field| path.segments().starts_with(field.path().segments()))
        .max_by_key(|field| field.path().segments().len())
        .is_some_and(|field| field.has_capability(ComponentCapability::Edit));
    if !permitted {
        return Err(EditorError::ReadOnlyField(path.clone()));
    }
    Ok(())
}

pub(super) fn set_field(
    scene: &mut SceneDocument,
    registry: &EditorRegistry,
    inherited: Option<&ExpandedScene>,
    entity: EntityUuid,
    schema: &ComponentSchema,
    path: &ComponentFieldPath,
    value: &ComponentValue,
) -> Result<(), EditorError> {
    if crate::collider::is_collider(schema.id()) {
        let source = inherited.map_or(&*scene, |expanded| &expanded.document);
        let record = row(source, entity)
            .ok_or(EditorError::MissingEntity(entity))?
            .components
            .get(schema.id())
            .ok_or_else(|| EditorError::MissingComponent {
                entity,
                component: schema.id().clone(),
            })?;
        let current = known(schema.id(), record, schema)?;
        for (field, replacement) in crate::collider::companions(current, schema.id(), path, value)?
        {
            let other = ComponentFieldPath::from_fields([field]);
            check_editable_field(schema, &other)?;
            write_field(
                scene,
                registry,
                inherited,
                entity,
                schema,
                &other,
                &replacement,
            )?;
        }
    }
    write_field(scene, registry, inherited, entity, schema, path, value)
}

fn variant_relative_path(
    expanded: &ExpandedScene,
    root: EntityUuid,
    entity: EntityUuid,
) -> Vec<EntityUuid> {
    if entity == root {
        Vec::new()
    } else if let Some(origin) = expanded.provenance.get(&entity) {
        if origin.instance == root {
            origin.child_path.clone()
        } else {
            let mut cp = vec![origin.instance];
            cp.extend(origin.child_path.iter().copied());
            cp
        }
    } else {
        vec![entity]
    }
}

fn write_field(
    scene: &mut SceneDocument,
    registry: &EditorRegistry,
    inherited: Option<&ExpandedScene>,
    entity: EntityUuid,
    schema: &ComponentSchema,
    path: &ComponentFieldPath,
    value: &ComponentValue,
) -> Result<(), EditorError> {
    let assets = scene.assets.clone();
    if let Some(variant) = scene.variant.as_mut() {
        let expanded = inherited.ok_or(EditorError::MissingEntity(entity))?;
        let target = row(&expanded.document, entity).ok_or(EditorError::MissingEntity(entity))?;
        let component = schema.id();
        let current =
            target
                .components
                .get(component)
                .ok_or_else(|| EditorError::MissingComponent {
                    entity,
                    component: component.clone(),
                })?;
        let current = known(component, current, schema)?;
        let canonical_path = current
            .canonicalize_path_with_schema(path, schema)
            .unwrap_or_else(|_| path.clone());
        if current
            .read_path_with_schema(&canonical_path, schema)
            .is_ok_and(|cur| cur == *value)
        {
            return Ok(());
        }
        let mut changed = current.clone();
        changed.set_path_with_schema(&canonical_path, value.clone(), schema)?;
        check_read_only_fields(schema, current, &changed)?;
        validate_component_value(schema, &changed)?;
        super::edits::validate_compact_assets(schema, &changed)?;

        let catalog = registry.catalog();
        // 1. Direct edit to an entity authored inside `variant.added_children`.
        if let Some(added) = variant.added_children.iter_mut().find(|r| r.id == entity) {
            if added.prefab.is_none() || added.components.contains_key(component) {
                return set_record_field(
                    &mut added.components,
                    schema,
                    entity,
                    &canonical_path,
                    value,
                );
            }
            if let Some(inst) = added.prefab.as_mut() {
                if inst.added_components.contains_key(component) {
                    return set_record_field(
                        &mut inst.added_components,
                        schema,
                        entity,
                        &canonical_path,
                        value,
                    );
                }
                let mut remapped = value.clone();
                remap_references(&mut remapped, &mut |reference| {
                    expanded
                        .override_entity_reference(entity, reference)
                        .ok_or(EditorError::PrefabReferenceScope(reference))
                })?;
                let ov_path = PrefabOverridePath::new([], component.clone(), canonical_path)?;
                return write_override_into_maps(
                    &mut inst.overrides,
                    &mut inst.override_baselines,
                    &mut inst.keyed_list_patches,
                    Some(target),
                    |addr| expanded.parse_override(entity, addr, catalog),
                    &ov_path,
                    &remapped,
                    catalog,
                    &assets,
                );
            }
        }
        // 2. Edit targeting a descendant of a mounted `added_children` entity.
        if let Some(origin) = expanded.provenance.get(&entity)
            && let Some(added_mount) = variant
                .added_children
                .iter_mut()
                .find(|r| r.id == origin.instance)
            && let Some(inst) = added_mount.prefab.as_mut()
        {
            let mut remapped = value.clone();
            remap_references(&mut remapped, &mut |reference| {
                expanded
                    .override_entity_reference(origin.instance, reference)
                    .ok_or(EditorError::PrefabReferenceScope(reference))
            })?;
            let ov_path = PrefabOverridePath::new(
                origin.child_path.clone(),
                component.clone(),
                canonical_path,
            )?;
            return write_override_into_maps(
                &mut inst.overrides,
                &mut inst.override_baselines,
                &mut inst.keyed_list_patches,
                Some(target),
                |addr| expanded.parse_override(origin.instance, addr, catalog),
                &ov_path,
                &remapped,
                catalog,
                &assets,
            );
        }

        // 3. Edit targeting an inherited root, child, or inherited nested mount descendant.
        let root = expanded
            .document
            .entities
            .iter()
            .find(|r| r.parent.is_none())
            .map(|r| r.id)
            .ok_or(EditorError::MissingEntity(entity))?;
        let relative = variant_relative_path(expanded, root, entity);
        let override_path = PrefabOverridePath::new(relative, component.clone(), canonical_path)?;
        return write_override_into_maps(
            &mut variant.overrides,
            &mut variant.override_baselines,
            &mut variant.keyed_list_patches,
            Some(target),
            |addr| PrefabOverridePath::parse(addr, catalog),
            &override_path,
            value,
            catalog,
            &assets,
        );
    }

    match inherited {
        None => {
            let target = row_mut(scene, entity)?;
            set_record_field(&mut target.components, schema, entity, path, value)
        }
        Some(expanded) => {
            let component = schema.id();
            let origin = expanded
                .provenance
                .get(&entity)
                .ok_or(EditorError::MissingEntity(entity))?;
            let target = expanded
                .resolve_target(origin.instance, &origin.child_path)
                .ok_or(EditorError::MissingEntity(entity))?;
            let current =
                target
                    .components
                    .get(component)
                    .ok_or_else(|| EditorError::MissingComponent {
                        entity,
                        component: component.clone(),
                    })?;
            let current = known(component, current, schema)?;
            // Canonicalize any Index targeting a KeyedList into a stable [key=...] path!
            let canonical_path = current
                .canonicalize_path_with_schema(path, schema)
                .unwrap_or_else(|_| path.clone());
            if current
                .read_path_with_schema(&canonical_path, schema)
                .is_ok_and(|current| current == *value)
            {
                return Ok(());
            }
            let mut changed = current.clone();
            changed.set_path_with_schema(&canonical_path, value.clone(), schema)?;
            check_read_only_fields(schema, current, &changed)?;
            validate_component_value(schema, &changed)?;
            super::edits::validate_compact_assets(schema, &changed)?;
            store_inherited_field(
                scene,
                registry,
                expanded,
                entity,
                schema,
                &canonical_path,
                value,
            )
        }
    }
}

fn remap_patch_references(
    patch: &KeyedListPatch,
    expanded: &ExpandedScene,
    instance: EntityUuid,
) -> Result<KeyedListPatch, EditorError> {
    let mut patch_remapped = patch.clone();
    for ins in &mut patch_remapped.insert {
        remap_references(&mut ins.value, &mut |reference| {
            expanded
                .override_entity_reference(instance, reference)
                .ok_or(EditorError::PrefabReferenceScope(reference))
        })?;
    }
    for fields in patch_remapped.patch.values_mut() {
        for val in fields.values_mut() {
            remap_references(val, &mut |reference| {
                expanded
                    .override_entity_reference(instance, reference)
                    .ok_or(EditorError::PrefabReferenceScope(reference))
            })?;
        }
    }
    Ok(patch_remapped)
}

/// Applies a structured [`KeyedListPatch`] to an inherited prefab or `PrefabVariant` entity by
/// composing it sparsely into `keyed_list_patches` (absorbing any child `[key=...]` overrides or
/// updating an existing covering whole-list/ancestor override), capturing the true base list
/// baseline on first edit.
#[allow(clippy::too_many_arguments)]
pub(super) fn store_keyed_list_patch(
    scene: &mut SceneDocument,
    registry: &EditorRegistry,
    expanded: &ExpandedScene,
    entity: EntityUuid,
    schema: &ComponentSchema,
    list_path: &ComponentFieldPath,
    patch: &KeyedListPatch,
    resulting_list: &ComponentValue,
) -> Result<(), EditorError> {
    let component = schema.id();
    let catalog = registry.catalog();
    let assets = scene.assets.clone();

    if let Some(variant) = scene.variant.as_mut() {
        let target = row(&expanded.document, entity).ok_or(EditorError::MissingEntity(entity))?;
        // 1. Direct edit on an entity in `variant.added_children`.
        if let Some(added) = variant.added_children.iter_mut().find(|r| r.id == entity) {
            if added.prefab.is_none() || added.components.contains_key(component) {
                return set_record_field(
                    &mut added.components,
                    schema,
                    entity,
                    list_path,
                    resulting_list,
                );
            }
            if let Some(inst) = added.prefab.as_mut() {
                if inst.added_components.contains_key(component) {
                    return set_record_field(
                        &mut inst.added_components,
                        schema,
                        entity,
                        list_path,
                        resulting_list,
                    );
                }
                let patch_remapped = remap_patch_references(patch, expanded, entity)?;
                let override_path =
                    PrefabOverridePath::new([], component.clone(), list_path.clone())?;
                return store_keyed_list_patch_into_maps(
                    &mut inst.overrides,
                    &mut inst.override_baselines,
                    &mut inst.keyed_list_patches,
                    target,
                    |addr| expanded.parse_override(entity, addr, catalog),
                    &override_path,
                    &patch_remapped,
                    resulting_list,
                    catalog,
                    &assets,
                );
            }
        }
        // 2. Descendant of a mounted `added_children` entity.
        if let Some(origin) = expanded.provenance.get(&entity)
            && let Some(added_mount) = variant
                .added_children
                .iter_mut()
                .find(|r| r.id == origin.instance)
            && let Some(inst) = added_mount.prefab.as_mut()
        {
            let patch_remapped = remap_patch_references(patch, expanded, origin.instance)?;
            let override_path = PrefabOverridePath::new(
                origin.child_path.clone(),
                component.clone(),
                list_path.clone(),
            )?;
            return store_keyed_list_patch_into_maps(
                &mut inst.overrides,
                &mut inst.override_baselines,
                &mut inst.keyed_list_patches,
                target,
                |addr| expanded.parse_override(origin.instance, addr, catalog),
                &override_path,
                &patch_remapped,
                resulting_list,
                catalog,
                &assets,
            );
        }
        // 3. Inherited variant root, inherited child, or inherited nested mount descendant.
        let root = expanded
            .document
            .entities
            .iter()
            .find(|r| r.parent.is_none())
            .map(|r| r.id)
            .ok_or(EditorError::MissingEntity(entity))?;
        let relative = variant_relative_path(expanded, root, entity);
        let override_path =
            PrefabOverridePath::new(relative, component.clone(), list_path.clone())?;
        return store_keyed_list_patch_into_maps(
            &mut variant.overrides,
            &mut variant.override_baselines,
            &mut variant.keyed_list_patches,
            target,
            |addr| PrefabOverridePath::parse(addr, catalog),
            &override_path,
            patch,
            resulting_list,
            catalog,
            &assets,
        );
    }

    let origin = expanded
        .provenance
        .get(&entity)
        .ok_or(EditorError::MissingEntity(entity))?;
    if origin.child_path.is_empty() {
        let target_row = row_mut(scene, origin.instance)?;
        if target_row.components.contains_key(component) {
            return set_record_field(
                &mut target_row.components,
                schema,
                entity,
                list_path,
                resulting_list,
            );
        }
        let instance = target_row
            .prefab
            .as_mut()
            .ok_or(EditorError::NotPrefabInstance(entity))?;
        if instance.added_components.contains_key(component) {
            return set_record_field(
                &mut instance.added_components,
                schema,
                entity,
                list_path,
                resulting_list,
            );
        }
    }

    let target = expanded
        .resolve_target(origin.instance, &origin.child_path)
        .ok_or(EditorError::MissingEntity(entity))?;
    let override_path = PrefabOverridePath::new(
        origin.child_path.clone(),
        component.clone(),
        list_path.clone(),
    )?;
    let patch_remapped = remap_patch_references(patch, expanded, origin.instance)?;
    let mut remapped_result = resulting_list.clone();
    remap_references(&mut remapped_result, &mut |reference| {
        expanded
            .override_entity_reference(origin.instance, reference)
            .ok_or(EditorError::PrefabReferenceScope(reference))
    })?;
    let instance = instance_mut(scene, origin.instance)?;
    store_keyed_list_patch_into_maps(
        &mut instance.overrides,
        &mut instance.override_baselines,
        &mut instance.keyed_list_patches,
        target,
        |addr| expanded.parse_override(origin.instance, addr, catalog),
        &override_path,
        &patch_remapped,
        &remapped_result,
        catalog,
        &assets,
    )
}

pub(super) fn set_component(
    scene: &mut SceneDocument,
    prefabs: &Library,
    registry: &EditorRegistry,
    previous: Option<&Arc<ExpandedScene>>,
    entity: EntityUuid,
    component: &ComponentTypeId,
    record: &SceneComponent,
) -> Result<(), EditorError> {
    let schema = registry.editable(component)?;
    let replacement = known(component, record, schema)?;
    let expanded = projection(scene, prefabs, registry, previous, entity)?;
    if let Some(expanded) = expanded {
        if scene.variant.is_some() {
            let target =
                row(&expanded.document, entity).ok_or(EditorError::MissingEntity(entity))?;
            // 1. Direct edit on a variant `added_children` entity.
            let is_direct_added = scene
                .variant
                .as_ref()
                .is_some_and(|v| v.added_children.iter().any(|r| r.id == entity));
            if is_direct_added {
                let is_mount = scene
                    .variant
                    .as_ref()
                    .and_then(|v| v.added_children.iter().find(|r| r.id == entity))
                    .is_some_and(|r| r.prefab.is_some());
                if !is_mount {
                    let added = scene
                        .variant
                        .as_mut()
                        .and_then(|v| v.added_children.iter_mut().find(|r| r.id == entity))
                        .ok_or(EditorError::MissingEntity(entity))?;
                    if let Some(current) = added.components.get(component) {
                        check_read_only_fields(
                            schema,
                            known(component, current, schema)?,
                            replacement,
                        )?;
                    }
                    added.components.insert(component.clone(), record.clone());
                    return Ok(());
                }
                if let Some(current) = target.components.get(component) {
                    let from = known(component, current, schema)?;
                    check_read_only_fields(schema, from, replacement)?;
                    let mut changed = Vec::new();
                    for field in schema.fields() {
                        if let Ok(value) = replacement.get_path(field.path())
                            && from.get_path(field.path()).ok() != Some(value)
                        {
                            changed.push((field.path().clone(), value.clone()));
                        }
                    }
                    for (path, value) in changed {
                        write_field(
                            scene,
                            registry,
                            Some(&expanded),
                            entity,
                            schema,
                            &path,
                            &value,
                        )?;
                    }
                    return Ok(());
                }
                let mut value = replacement.clone();
                remap_references(&mut value, &mut |reference| {
                    expanded
                        .override_entity_reference(entity, reference)
                        .ok_or(EditorError::PrefabReferenceScope(reference))
                })?;
                let added = scene
                    .variant
                    .as_mut()
                    .and_then(|v| v.added_children.iter_mut().find(|r| r.id == entity))
                    .ok_or(EditorError::MissingEntity(entity))?;
                let instance = added
                    .prefab
                    .as_mut()
                    .ok_or(EditorError::NotPrefabInstance(entity))?;
                if instance.removed_components.remove(component) {
                    return set_component(
                        scene, prefabs, registry, None, entity, component, record,
                    );
                }
                instance.added_components.insert(
                    component.clone(),
                    SceneComponent::known(record.version(), value),
                );
                return Ok(());
            }

            // 2. Inherited variant entity (root, inherited child, or nested mount descendant).
            if let Some(current) = target.components.get(component) {
                let from = known(component, current, schema)?;
                check_read_only_fields(schema, from, replacement)?;
                let mut changed = Vec::new();
                for field in schema.fields() {
                    if let Ok(value) = replacement.get_path(field.path())
                        && from.get_path(field.path()).ok() != Some(value)
                    {
                        changed.push((field.path().clone(), value.clone()));
                    }
                }
                for (path, value) in changed {
                    write_field(
                        scene,
                        registry,
                        Some(&expanded),
                        entity,
                        schema,
                        &path,
                        &value,
                    )?;
                }
                return Ok(());
            }
            return Err(EditorError::InheritedPrefabChild);
        }

        let origin = expanded
            .provenance
            .get(&entity)
            .ok_or(EditorError::MissingEntity(entity))?;
        let target = expanded
            .resolve_target(origin.instance, &origin.child_path)
            .ok_or(EditorError::MissingEntity(entity))?;
        if let Some(current) = target.components.get(component) {
            let from = known(component, current, schema)?;
            check_read_only_fields(schema, from, replacement)?;
            let mut changed = Vec::new();
            for field in schema.fields() {
                if let Ok(value) = replacement.get_path(field.path())
                    && from.get_path(field.path()).ok() != Some(value)
                {
                    changed.push((field.path(), value));
                }
            }
            for (path, value) in changed {
                store_inherited_field(scene, registry, &expanded, entity, schema, path, value)?;
            }
        } else {
            if !origin.child_path.is_empty() {
                return Err(EditorError::InheritedPrefabChild);
            }
            let mut value = replacement.clone();
            remap_references(&mut value, &mut |reference| {
                expanded
                    .override_entity_reference(origin.instance, reference)
                    .ok_or(EditorError::PrefabReferenceScope(reference))
            })?;
            let instance = instance_mut(scene, origin.instance)?;
            if instance.removed_components.remove(component) {
                // Restore the inherited component, then apply any values the edit changed.
                return set_component(scene, prefabs, registry, None, entity, component, record);
            }
            instance.added_components.insert(
                component.clone(),
                SceneComponent::known(record.version(), value),
            );
        }
    } else {
        let records = &mut row_mut(scene, entity)?.components;
        if let Some(current) = records.get(component) {
            check_read_only_fields(schema, known(component, current, schema)?, replacement)?;
        }
        records.insert(component.clone(), record.clone());
    }
    Ok(())
}

fn store_inherited_field(
    scene: &mut SceneDocument,
    registry: &EditorRegistry,
    expanded: &ExpandedScene,
    entity: EntityUuid,
    schema: &ComponentSchema,
    path: &ComponentFieldPath,
    value: &ComponentValue,
) -> Result<(), EditorError> {
    let origin = expanded
        .provenance
        .get(&entity)
        .ok_or(EditorError::MissingEntity(entity))?;
    let component = schema.id();
    let mut value = value.clone();
    remap_references(&mut value, &mut |reference| {
        expanded
            .override_entity_reference(origin.instance, reference)
            .ok_or(EditorError::PrefabReferenceScope(reference))
    })?;
    if origin.child_path.is_empty() {
        let target = row_mut(scene, origin.instance)?;
        if target.components.contains_key(component) {
            return set_record_field(&mut target.components, schema, entity, path, &value);
        }
        let instance = target
            .prefab
            .as_mut()
            .ok_or(EditorError::NotPrefabInstance(entity))?;
        if instance.added_components.contains_key(component) {
            return set_record_field(&mut instance.added_components, schema, entity, path, &value);
        }
    }
    let path = PrefabOverridePath::new(origin.child_path.clone(), component.clone(), path.clone())?;
    write_override(scene, origin.instance, &path, expanded, registry, &value)
}

fn prune_instance_component_edits(
    instance: &mut PrefabInstance,
    expanded: &ExpandedScene,
    mount_id: EntityUuid,
    component: &ComponentTypeId,
    catalog: &nara_reflect::ComponentSchemaCatalog,
) {
    let removed_addresses: Vec<String> = instance
        .overrides
        .keys()
        .filter(|address| {
            expanded
                .parse_override(mount_id, address, catalog)
                .is_ok_and(|path| path.child_path().is_empty() && path.component() == component)
        })
        .cloned()
        .collect();
    for addr in removed_addresses {
        instance.overrides.remove(&addr);
        instance.override_baselines.remove(&addr);
    }
    let removed_patches: Vec<String> = instance
        .keyed_list_patches
        .keys()
        .filter(|address| {
            expanded
                .parse_override(mount_id, address, catalog)
                .is_ok_and(|path| path.child_path().is_empty() && path.component() == component)
        })
        .cloned()
        .collect();
    for addr in removed_patches {
        instance.keyed_list_patches.remove(&addr);
        instance.override_baselines.remove(&addr);
    }
}

pub(super) fn remove_component(
    scene: &mut SceneDocument,
    prefabs: &Library,
    registry: &EditorRegistry,
    entity: EntityUuid,
    component: &ComponentTypeId,
) -> Result<(), EditorError> {
    if let Some(expanded) = projection(scene, prefabs, registry, None, entity)? {
        if let Some(variant) = scene.variant.as_mut() {
            if let Some(added) = variant.added_children.iter_mut().find(|r| r.id == entity) {
                if let Some(instance) = added.prefab.as_mut() {
                    let present = expanded
                        .resolve_target(entity, &[])
                        .is_some_and(|row| row.components.contains_key(component));
                    if !present {
                        return Ok(());
                    }
                    if added.components.remove(component).is_none()
                        && instance.added_components.remove(component).is_none()
                    {
                        instance.removed_components.insert(component.clone());
                    }
                    prune_instance_component_edits(
                        instance,
                        &expanded,
                        entity,
                        component,
                        registry.catalog(),
                    );
                } else {
                    added.components.remove(component);
                }
                return Ok(());
            }
            return Err(EditorError::InheritedPrefabChild);
        }

        let origin = expanded
            .provenance
            .get(&entity)
            .ok_or(EditorError::MissingEntity(entity))?;
        if !origin.child_path.is_empty() {
            return Err(EditorError::InheritedPrefabChild);
        }
        let target = row_mut(scene, origin.instance)?;
        let instance = target
            .prefab
            .as_mut()
            .ok_or(EditorError::NotPrefabInstance(entity))?;
        let present = expanded
            .resolve_target(origin.instance, &[])
            .is_some_and(|row| row.components.contains_key(component));
        if !present {
            return Ok(());
        }
        if target.components.remove(component).is_none()
            && instance.added_components.remove(component).is_none()
        {
            instance.removed_components.insert(component.clone());
        }
        prune_instance_component_edits(
            instance,
            &expanded,
            origin.instance,
            component,
            registry.catalog(),
        );
    } else {
        row_mut(scene, entity)?.components.remove(component);
    }
    Ok(())
}

pub(super) fn revert(
    scene: &mut SceneDocument,
    edit: &PrefabFieldOverride,
    registry: &EditorRegistry,
    library: &Library,
) -> Result<(), EditorError> {
    revert_to_layer(scene, edit, PrefabLayerTarget::Immediate, registry, library)
}

pub(super) fn revert_to_layer(
    scene: &mut SceneDocument,
    edit: &PrefabFieldOverride,
    target: PrefabLayerTarget,
    registry: &EditorRegistry,
    library: &Library,
) -> Result<(), EditorError> {
    matching_override(scene, edit)?;
    if target == PrefabLayerTarget::Immediate {
        if !edit.includes_geometry() {
            if let Some(variant) = scene.variant.as_mut() {
                variant.overrides.remove(&edit.address);
                variant.override_baselines.remove(&edit.address);
            } else {
                let instance = instance_mut(scene, edit.instance)?;
                instance.overrides.remove(&edit.address);
                instance.override_baselines.remove(&edit.address);
            }
            return Ok(());
        }
        let expanded = expand(scene, library, registry)?.ok_or(EditorError::StalePrefabOverride)?;
        return clear_applied_overrides(scene, edit, registry, &expanded);
    }

    // Revert to a deeper layer (`Asset(id)` or `RootBase`): read the effective value at that
    // target layer, clear the local override if it already matches the immediate parent, or write
    // an override restoring the target layer's value.
    let expanded = expand(scene, library, registry)?.ok_or(EditorError::StalePrefabOverride)?;
    let catalog = registry.catalog();
    let chain = resolve_layer_chain(
        scene,
        &expanded,
        library,
        edit.instance,
        edit.asset,
        &edit.path,
    )?;
    let target_index = match target {
        PrefabLayerTarget::Immediate => 0,
        PrefabLayerTarget::RootBase => chain.len().saturating_sub(1),
        PrefabLayerTarget::Asset(asset) => chain
            .iter()
            .position(|step| step.asset == asset)
            .ok_or(EditorError::MissingPrefab(asset))?,
    };
    let target_step = &chain[target_index];
    let target_doc = library
        .get(&target_step.asset)
        .ok_or(EditorError::MissingPrefab(target_step.asset))?;
    let target_expanded = expand(target_doc, library, registry)?;
    let target_view = target_expanded
        .as_deref()
        .map(|e| &e.document)
        .unwrap_or(target_doc);
    let target_entity = if target_step.relative_child_path.is_empty() {
        target_view.entities.iter().find(|r| r.parent.is_none())
    } else if target_step.relative_child_path.len() == 1 {
        row(target_view, target_step.relative_child_path[0])
    } else if let Some(exp) = target_expanded.as_deref() {
        exp.resolve_target(
            target_step.relative_child_path[0],
            &target_step.relative_child_path[1..],
        )
    } else {
        None
    }
    .ok_or(EditorError::StalePrefabOverride)?;

    let schema = registry.editable(edit.path.component())?;
    let target_record = target_entity
        .components
        .get(edit.path.component())
        .ok_or(EditorError::StalePrefabOverride)?;
    let target_component = known(edit.path.component(), target_record, schema)?;
    let mut target_val = target_component.read_path_with_schema(edit.path.field(), schema)?;
    let mut target_geometry = edit
        .includes_geometry()
        .then(|| collider::geometry(edit.path.component(), target_component));

    // First remove the local override to see what the immediate parent provides.
    clear_applied_overrides(scene, edit, registry, &expanded)?;
    let without_local =
        expand(scene, library, registry)?.ok_or(EditorError::StalePrefabOverride)?;
    let without_target =
        resolve_consumer_entity(scene, &without_local, edit.instance, edit.path.child_path())
            .ok_or(EditorError::StalePrefabOverride)?;

    // Copy any asset aliases referenced by the reverted target value (and collider geometry) from
    // `target_view` / `target_doc` / `library` into `scene.assets`.
    let copy_from_sources =
        |dest: &mut SceneDocument, val: &ComponentValue, shape: Option<&ComponentValueShape>| {
            visit_assets(val, shape, &mut |asset_id| {
                if dest.assets.values().any(|entry| entry.id == asset_id) {
                    return;
                }
                if let Some(record) = target_view
                    .assets
                    .values()
                    .chain(target_doc.assets.values())
                    .chain(library.values().flat_map(|d| d.assets.values()))
                    .find(|entry| entry.id == asset_id)
                {
                    declare_asset(&mut dest.assets, record.clone());
                } else if let Some(hint) = target_expanded
                    .as_deref()
                    .and_then(|exp| exp.asset_hints.get(&asset_id))
                {
                    declare_asset(
                        &mut dest.assets,
                        SceneAssetRecord {
                            id: asset_id,
                            hint: hint.clone(),
                        },
                    );
                }
            });
        };

    // Remap EntityRefs from `target_step`'s local namespace into the consumer's override namespace.
    let outermost_mount_asset = chain
        .iter()
        .find(|step| step.expanded_mount == target_step.expanded_mount)
        .map(|step| step.asset)
        .unwrap_or(target_step.asset);
    let is_variant_scene = scene.variant.is_some();
    let remap_from_target = |val: &mut ComponentValue| -> Result<(), EditorError> {
        if is_variant_scene {
            return Ok(());
        }
        remap_references(val, &mut |reference| {
            if let Some(expanded_id) = without_local
                .expanded_entity_reference_in(
                    target_step.expanded_mount,
                    target_step.asset,
                    reference,
                )
                .or_else(|| {
                    without_local.expanded_entity_reference_in(
                        target_step.expanded_mount,
                        outermost_mount_asset,
                        reference,
                    )
                })
            {
                return without_local
                    .override_entity_reference(edit.instance, expanded_id)
                    .ok_or(EditorError::PrefabReferenceScope(expanded_id));
            }
            Ok(reference)
        })
    };

    let field_shape = edit.path.value_shape(catalog)?;
    copy_from_sources(scene, &target_val, field_shape.as_deref());
    remap_from_target(&mut target_val)?;
    if let Some(ComponentValue::Map(fields)) = target_geometry.as_mut() {
        for (name, v) in fields {
            let fp = ComponentFieldPath::from_fields([name.as_str()]);
            let shape = schema
                .fields()
                .iter()
                .find(|f| f.path() == &fp)
                .map(|f| f.shape());
            copy_from_sources(scene, v, shape);
            remap_from_target(v)?;
        }
    }

    let immediate_val =
        resolve_consumer_value(scene, &without_local, edit.instance, &edit.path, catalog)?;
    let immediate_matches = if let Some(ref geometry) = target_geometry {
        let immediate_geom = without_target
            .components
            .get(edit.path.component())
            .and_then(SceneComponent::value)
            .map(|v| collider::geometry(edit.path.component(), v));
        nara_reflect::same_representation(&immediate_val, &target_val)
            && immediate_geom
                .as_ref()
                .is_some_and(|g| nara_reflect::same_representation(g, geometry))
    } else {
        nara_reflect::same_representation(&immediate_val, &target_val)
    };
    if immediate_matches {
        return Ok(());
    }

    // Immediate parent shadows the target layer; write override(s) restoring `target_val` (and
    // collider geometry companion fields when reverting a collider discriminator).
    let assets = scene.assets.clone();
    let write_reverted = |scene: &mut SceneDocument,
                          path: &PrefabOverridePath,
                          val: &ComponentValue|
     -> Result<(), EditorError> {
        if let Some(variant) = scene.variant.as_mut() {
            write_override_into_maps(
                &mut variant.overrides,
                &mut variant.override_baselines,
                &mut variant.keyed_list_patches,
                Some(without_target),
                |addr| PrefabOverridePath::parse(addr, catalog),
                path,
                val,
                catalog,
                &assets,
            )
        } else {
            let instance = instance_mut(scene, edit.instance)?;
            write_override_into_maps(
                &mut instance.overrides,
                &mut instance.override_baselines,
                &mut instance.keyed_list_patches,
                Some(without_target),
                |addr| without_local.parse_override(edit.instance, addr, catalog),
                path,
                val,
                catalog,
                &assets,
            )
        }
    };
    write_reverted(scene, &edit.path, &target_val)?;
    if let Some(geometry) = &target_geometry
        && let Some(fields) = geometry.as_map()
    {
        for (name, v) in fields {
            let geom_path = PrefabOverridePath::new(
                edit.path.child_path().iter().copied(),
                edit.path.component().clone(),
                ComponentFieldPath::from_fields([name.as_str()]),
            )?;
            write_reverted(scene, &geom_path, v)?;
        }
    }
    Ok(())
}

fn clear_applied_overrides(
    scene: &mut SceneDocument,
    edit: &PrefabFieldOverride,
    registry: &EditorRegistry,
    expanded: &ExpandedScene,
) -> Result<(), EditorError> {
    let catalog = registry.catalog();
    let path = edit.path();
    let geometry = if edit.includes_geometry() {
        Some(applied_value_with_catalog(
            scene,
            expanded,
            edit.instance,
            path,
            catalog,
        )?)
    } else {
        None
    };
    if let Some(variant) = scene.variant.as_mut() {
        variant.overrides.remove(&edit.address);
        variant.override_baselines.remove(&edit.address);
        if let Some(geometry) = &geometry {
            let removed: Vec<String> = variant
                .overrides
                .keys()
                .filter(|address| {
                    PrefabOverridePath::parse(address, catalog).is_ok_and(|other| {
                        other.child_path() == path.child_path()
                            && other.component() == path.component()
                            && matches!(
                                other.field().segments().first(),
                                Some(ComponentFieldPathSegment::Field(field))
                                    if field == "mesh" || geometry.get(field).is_some()
                            )
                    })
                })
                .cloned()
                .collect();
            for addr in removed {
                variant.overrides.remove(&addr);
                variant.override_baselines.remove(&addr);
            }
        }
        return Ok(());
    }

    let instance = instance_mut(scene, edit.instance)?;
    instance.overrides.remove(&edit.address);
    instance.override_baselines.remove(&edit.address);
    if let Some(geometry) = &geometry {
        let instance = instance_mut(scene, edit.instance)?;
        let removed: Vec<String> = instance
            .overrides
            .keys()
            .filter(|address| {
                expanded
                    .parse_override(edit.instance, address, catalog)
                    .is_ok_and(|other| {
                        other.child_path() == path.child_path()
                            && other.component() == path.component()
                            && matches!(
                                other.field().segments().first(),
                                Some(ComponentFieldPathSegment::Field(field))
                                    if field == "mesh" || geometry.get(field).is_some()
                            )
                    })
            })
            .cloned()
            .collect();
        for addr in removed {
            instance.overrides.remove(&addr);
            instance.override_baselines.remove(&addr);
        }
    }
    Ok(())
}

fn matching_override(scene: &SceneDocument, edit: &PrefabFieldOverride) -> Result<(), EditorError> {
    if scene.id != edit.document {
        return Err(EditorError::StalePrefabOverride);
    }
    if let Some(variant) = &scene.variant {
        if variant.base_prefab == edit.asset
            && variant.overrides.get(&edit.address) == Some(&edit.raw)
        {
            return Ok(());
        }
        return Err(EditorError::StalePrefabOverride);
    }
    row(scene, edit.instance)
        .and_then(|row| row.prefab.as_ref())
        .filter(|instance| {
            instance.asset == edit.asset && instance.overrides.get(&edit.address) == Some(&edit.raw)
        })
        .map(drop)
        .ok_or(EditorError::StalePrefabOverride)
}

pub(super) fn projection(
    scene: &SceneDocument,
    prefabs: &Library,
    registry: &EditorRegistry,
    previous: Option<&Arc<ExpandedScene>>,
    entity: EntityUuid,
) -> Result<Option<Arc<ExpandedScene>>, EditorError> {
    if scene.variant.is_none() && row(scene, entity).is_some_and(|row| row.prefab.is_none()) {
        return Ok(None);
    }
    let expanded = if let Some(previous) = previous {
        Some(Arc::clone(previous))
    } else {
        expand(scene, prefabs, registry)?
    };
    if scene.variant.is_some() {
        return expanded
            .filter(|expanded| row(&expanded.document, entity).is_some())
            .map(Some)
            .ok_or(EditorError::MissingEntity(entity));
    }
    expanded
        .filter(|expanded| expanded.provenance.contains_key(&entity))
        .map(Some)
        .ok_or(EditorError::MissingEntity(entity))
}

pub(super) fn row(scene: &SceneDocument, id: EntityUuid) -> Option<&SceneEntity> {
    row_index(scene, id)
        .map(|index| &scene.entities[index])
        .or_else(|| scene.entities.iter().find(|row| row.id == id))
}

fn instance_mut(
    scene: &mut SceneDocument,
    id: EntityUuid,
) -> Result<&mut PrefabInstance, EditorError> {
    row_mut(scene, id)?
        .prefab
        .as_mut()
        .ok_or(EditorError::NotPrefabInstance(id))
}

fn set_record_field(
    records: &mut BTreeMap<ComponentTypeId, SceneComponent>,
    schema: &ComponentSchema,
    entity: EntityUuid,
    path: &ComponentFieldPath,
    value: &ComponentValue,
) -> Result<(), EditorError> {
    let component = schema.id();
    let record = records
        .get_mut(component)
        .ok_or_else(|| EditorError::MissingComponent {
            entity,
            component: component.clone(),
        })?;
    let current = known(component, record, schema)?;
    let mut replacement = current.clone();
    replacement.set_path_with_schema(path, value.clone(), schema)?;
    check_read_only_fields(schema, current, &replacement)?;
    validate_component_value(schema, &replacement)?;
    super::edits::validate_compact_assets(schema, &replacement)?;
    *record = SceneComponent::known(record.version(), replacement);
    Ok(())
}

fn check_read_only_fields(
    schema: &ComponentSchema,
    original: &ComponentValue,
    next: &ComponentValue,
) -> Result<(), EditorError> {
    for field in schema.fields() {
        if !field.has_capability(ComponentCapability::Edit)
            && original.get_path(field.path()).ok() != next.get_path(field.path()).ok()
        {
            return Err(EditorError::ReadOnlyField(field.path().clone()));
        }
    }
    Ok(())
}

fn build_single_key_patch(
    list_shape: &ComponentValueShape,
    item_key: ComponentPropertyKey,
    field_tail: &[ComponentFieldPathSegment],
    value: ComponentValue,
) -> Option<KeyedListPatch> {
    let mut unwrapped = list_shape;
    while let ComponentValueShape::Optional { value } = unwrapped {
        unwrapped = value;
    }
    let ComponentValueShape::KeyedList { item, key } = unwrapped else {
        return None;
    };
    let ComponentValueShape::Record { members } = item.as_ref() else {
        return None;
    };
    let key_member = members.iter().find(|m| m.id.as_ref() == Some(key))?;
    let mut patch = KeyedListPatch::default();
    let fields = patch.patch.entry(item_key).or_default();
    if field_tail.is_empty() {
        for member in members {
            if member.name == key_member.name {
                continue;
            }
            let fp = ComponentFieldPath::from_fields([member.name.as_str()]);
            if let Some(v) = value.get(&member.name) {
                fields.insert(fp, v.clone());
            } else if matches!(member.shape, ComponentValueShape::Optional { .. }) {
                fields.insert(fp, ComponentValue::Null);
            }
        }
    } else {
        fields.insert(ComponentFieldPath::new(field_tail.iter().cloned()), value);
    }
    Some(patch)
}

fn key_for_index_in_list(
    list_val: &ComponentValue,
    list_shape: &ComponentValueShape,
    index: u32,
) -> Option<ComponentPropertyKey> {
    let ComponentValue::List(items) = list_val else {
        return None;
    };
    let mut unwrapped = list_shape;
    while let ComponentValueShape::Optional { value } = unwrapped {
        unwrapped = value;
    }
    let ComponentValueShape::KeyedList { item, key } = unwrapped else {
        return None;
    };
    let ComponentValueShape::Record { members } = item.as_ref() else {
        return None;
    };
    let member = members.iter().find(|m| m.id.as_ref() == Some(key))?;
    items
        .get(index as usize)?
        .get(&member.name)
        .and_then(|v| ComponentPropertyKey::from_value(v.into()))
}

fn restore_descendant_baselines_into_parent(
    target_row: &SceneEntity,
    path: &PrefabOverridePath,
    descendants: &[(String, PrefabOverridePath)],
    override_baselines: &BTreeMap<String, OverrideBaseline>,
    catalog: &nara_reflect::ComponentSchemaCatalog,
    assets: &BTreeMap<String, SceneAssetRecord>,
) -> Option<OverrideBaseline> {
    let schema = catalog
        .components()
        .iter()
        .find(|s| s.id() == path.component())?;
    let record = target_row.components.get(path.component())?;
    let current_comp = record.value()?;
    let mut base_parent = current_comp
        .read_path_with_schema(path.field(), schema)
        .ok()?;
    let parent_shape = path.value_shape(catalog).ok().flatten();

    for (desc_addr, desc_path) in descendants {
        let Some(rel_segs) = desc_path
            .field()
            .segments()
            .strip_prefix(path.field().segments())
        else {
            continue;
        };
        if rel_segs.is_empty() {
            continue;
        }
        let Some(baseline) = override_baselines.get(desc_addr) else {
            continue;
        };
        if baseline.removed || baseline.schema_version != record.version() {
            continue;
        }
        let Some(old_raw) = baseline.value.as_ref() else {
            continue;
        };
        let Ok(old_child_val) = decode_override_value(desc_path, old_raw, catalog, assets) else {
            continue;
        };
        let rel_path = ComponentFieldPath::new(rel_segs.iter().cloned());
        if let Some(shape) = parent_shape.as_deref() {
            if let Ok(resolved) = base_parent.resolve_set_path_with_shape(&rel_path, shape) {
                let _ = base_parent.set_path(&resolved, old_child_val);
            }
        } else {
            let _ = base_parent.set_path(&rel_path, old_child_val);
        }
    }

    encode_override_value(path, &base_parent, catalog, assets)
        .ok()
        .map(|raw| OverrideBaseline {
            value: Some(raw),
            removed: false,
            schema_version: record.version(),
        })
}

/// Unified parent/child/keyed-list override normalization shared across scene instances
/// (`write_override`), open `PrefabVariant` documents (`write_field`), `apply_value_to_variant`,
/// and `revert_to_layer`.
#[allow(clippy::too_many_arguments)]
fn write_override_into_maps(
    overrides: &mut BTreeMap<String, RawRon>,
    override_baselines: &mut BTreeMap<String, OverrideBaseline>,
    keyed_list_patches: &mut BTreeMap<String, RawKeyedListPatch>,
    target_row: Option<&SceneEntity>,
    parse_addr: impl Fn(&str) -> Result<PrefabOverridePath, PrefabOverrideError>,
    path: &PrefabOverridePath,
    value: &ComponentValue,
    catalog: &nara_reflect::ComponentSchemaCatalog,
    assets: &BTreeMap<String, SceneAssetRecord>,
) -> Result<(), EditorError> {
    // 1. If `keyed_list_patches` already owns a strict ancestor KeyedList path of `path`
    //    (e.g. `edit_keyed_list_item_field` writing `slots[key="a"].damage` after a KeyedListPatch
    //    on `slots`), fold this field edit into `patch.patch` instead of colliding!
    let ancestor_patch = keyed_list_patches.iter().find_map(|(address, raw_patch)| {
        let pp = parse_addr(address).ok()?;
        if pp.child_path() == path.child_path() && pp.component() == path.component() {
            let rest = path
                .field()
                .segments()
                .strip_prefix(pp.field().segments())?;
            if !rest.is_empty() {
                return Some((address.clone(), pp, raw_patch.clone(), rest.to_vec()));
            }
        }
        None
    });
    if let Some((patch_addr, pp, raw_patch, rest)) = ancestor_patch {
        let (list_shape, existing_patch) =
            decode_keyed_list_patch(&pp, &patch_addr, &raw_patch, catalog, assets)?;
        let item_key_and_tail = match rest.split_first() {
            Some((ComponentFieldPathSegment::Key(item_key), tail)) => {
                Some((item_key.clone(), tail))
            }
            Some((ComponentFieldPathSegment::Index(idx), tail)) => target_row
                .and_then(|row| {
                    let schema = catalog
                        .components()
                        .iter()
                        .find(|s| s.id() == pp.component())?;
                    let cur_list = row
                        .components
                        .get(pp.component())?
                        .value()?
                        .read_path_with_schema(pp.field(), schema)
                        .ok()?;
                    key_for_index_in_list(&cur_list, &list_shape, *idx)
                })
                .map(|k| (k, tail)),
            _ => None,
        };
        if let Some((item_key, field_tail)) = item_key_and_tail
            && let Some(delta) =
                build_single_key_patch(&list_shape, item_key, field_tail, value.clone())
        {
            let composed = compose_keyed_list_patches(&existing_patch, &delta, &list_shape, None)
                .map_err(|err| {
                EditorError::PrefabOverride(PrefabOverrideError::KeyedListPatch(
                    patch_addr.clone(),
                    Box::new(err),
                ))
            })?;
            let encoded = encode_keyed_list_patch(&pp, &patch_addr, &composed, catalog, assets)?;
            keyed_list_patches.insert(patch_addr, encoded);
            return Ok(());
        }
    }

    // 2. If a parent field already has an override, update the nested value within that override
    //    so a change to one channel cannot discard other explicitly set channels.
    let ancestor_override = overrides.iter().find_map(|(address, raw)| {
        let parent = parse_addr(address).ok()?;
        if parent.child_path() == path.child_path() && parent.component() == path.component() {
            let rest = path
                .field()
                .segments()
                .strip_prefix(parent.field().segments())?;
            if !rest.is_empty() {
                return Some((address.clone(), parent, raw.clone(), rest.to_vec()));
            }
        }
        None
    });
    if let Some((key, parent, raw, rest)) = ancestor_override {
        let mut replacement = decode_override_value(&parent, &raw, catalog, assets)?;
        let rest_path = ComponentFieldPath::new(rest);
        if let Ok(Some(parent_shape)) = parent.value_shape(catalog) {
            let resolved = replacement
                .resolve_path_with_shape(&rest_path, &parent_shape)
                .or_else(|err| {
                    if matches!(err, ComponentFieldPathError::MissingField { .. })
                        && !rest_path
                            .segments()
                            .iter()
                            .any(|s| matches!(s, ComponentFieldPathSegment::Key(_)))
                    {
                        Ok(rest_path.clone())
                    } else {
                        Err(err)
                    }
                })?;
            replacement.set_path(&resolved, value.clone())?;
        } else {
            replacement.set_path(&rest_path, value.clone())?;
        }
        let encoded = encode_override_value(&parent, &replacement, catalog, assets)?;
        overrides.insert(key, encoded);
        return Ok(());
    }

    // 3. Otherwise, write at `canonical`, normalizing any overlapping/descendant overrides or
    //    keyed_list_patches and preserving the true un-overridden parent baseline.
    let canonical = path.canonical_key(catalog);
    let encoded = encode_override_value(path, value, catalog, assets)?;

    let overlapping_overrides: Vec<(String, PrefabOverridePath)> = overrides
        .keys()
        .filter_map(|address| {
            let existing = parse_addr(address).ok()?;
            (existing.child_path() == path.child_path()
                && existing.component() == path.component()
                && existing
                    .field()
                    .segments()
                    .starts_with(path.field().segments()))
            .then(|| (address.clone(), existing))
        })
        .collect();
    let overlapping_patches: Vec<(String, PrefabOverridePath)> = keyed_list_patches
        .keys()
        .filter_map(|address| {
            let existing = parse_addr(address).ok()?;
            (existing.child_path() == path.child_path()
                && existing.component() == path.component()
                && existing
                    .field()
                    .segments()
                    .starts_with(path.field().segments()))
            .then(|| (address.clone(), existing))
        })
        .collect();

    if !override_baselines.contains_key(&canonical) {
        // First check if an exact same-path alias (in overrides or keyed_list_patches) already
        // captured the true un-overridden baseline before this edit!
        let existing_same_baseline = overlapping_overrides
            .iter()
            .chain(overlapping_patches.iter())
            .find(|(_, existing)| existing.field() == path.field())
            .and_then(|(addr, _)| override_baselines.get(addr).cloned());
        if let Some(baseline) = existing_same_baseline {
            override_baselines.insert(canonical.clone(), baseline);
        } else if let Some(target_row) = target_row {
            let descendants: Vec<(String, PrefabOverridePath)> = overlapping_overrides
                .iter()
                .chain(overlapping_patches.iter())
                .filter(|(_, existing)| {
                    existing.field().segments().len() > path.field().segments().len()
                })
                .cloned()
                .collect();
            let baseline = if descendants.is_empty() {
                capture_override_baseline(target_row, path, catalog, assets).ok()
            } else {
                restore_descendant_baselines_into_parent(
                    target_row,
                    path,
                    &descendants,
                    override_baselines,
                    catalog,
                    assets,
                )
                .or_else(|| capture_override_baseline(target_row, path, catalog, assets).ok())
            };
            if let Some(baseline) = baseline {
                override_baselines.insert(canonical.clone(), baseline);
            }
        }
    }

    for (addr, _) in overlapping_overrides {
        if addr != canonical {
            overrides.remove(&addr);
            override_baselines.remove(&addr);
        }
    }
    for (addr, _) in overlapping_patches {
        keyed_list_patches.remove(&addr);
        if addr != canonical {
            override_baselines.remove(&addr);
        }
    }
    overrides.insert(canonical, encoded);
    Ok(())
}

/// Composes an incoming [`KeyedListPatch`] delta against any existing `keyed_list_patches` entry
/// and absorbs any child `[key=...]` field overrides under `override_path` into `patch.patch`.
#[allow(clippy::too_many_arguments)]
fn store_keyed_list_patch_into_maps(
    overrides: &mut BTreeMap<String, RawRon>,
    override_baselines: &mut BTreeMap<String, OverrideBaseline>,
    keyed_list_patches: &mut BTreeMap<String, RawKeyedListPatch>,
    target_row: &SceneEntity,
    parse_addr: impl Fn(&str) -> Result<PrefabOverridePath, PrefabOverrideError>,
    override_path: &PrefabOverridePath,
    patch_remapped: &KeyedListPatch,
    resulting_list: &ComponentValue,
    catalog: &nara_reflect::ComponentSchemaCatalog,
    assets: &BTreeMap<String, SceneAssetRecord>,
) -> Result<(), EditorError> {
    let key = override_path.canonical_key(catalog);

    // 1. If an explicit whole-list or ancestor override already covers `override_path`, update it
    //    in place instead of creating an overlapping override + keyed_list_patch pair.
    let has_covering_override = overrides.keys().any(|addr| {
        parse_addr(addr).is_ok_and(|existing| {
            existing.child_path() == override_path.child_path()
                && existing.component() == override_path.component()
                && override_path
                    .field()
                    .segments()
                    .starts_with(existing.field().segments())
        })
    });
    if has_covering_override {
        return write_override_into_maps(
            overrides,
            override_baselines,
            keyed_list_patches,
            Some(target_row),
            parse_addr,
            override_path,
            resulting_list,
            catalog,
            assets,
        );
    }

    let (list_shape, _) = decode_keyed_list_patch(
        override_path,
        &key,
        &RawKeyedListPatch::default(),
        catalog,
        assets,
    )?;

    // 2. Absorb any strict child overrides under `override_path` from `overrides` into `seed_patch`
    //    and recover the un-overridden base list baseline BEFORE removing child baselines.
    let child_overrides: Vec<(
        String,
        PrefabOverridePath,
        RawRon,
        Vec<ComponentFieldPathSegment>,
    )> = overrides
        .iter()
        .filter_map(|(addr, raw)| {
            let existing = parse_addr(addr).ok()?;
            if existing.child_path() == override_path.child_path()
                && existing.component() == override_path.component()
            {
                let rest = existing
                    .field()
                    .segments()
                    .strip_prefix(override_path.field().segments())?
                    .to_vec();
                if !rest.is_empty() {
                    return Some((addr.clone(), existing, raw.clone(), rest));
                }
            }
            None
        })
        .collect();

    if !override_baselines.contains_key(&key) {
        let descendants: Vec<(String, PrefabOverridePath)> = child_overrides
            .iter()
            .map(|(addr, path, _, _)| (addr.clone(), path.clone()))
            .collect();
        let baseline = if descendants.is_empty() {
            capture_override_baseline(target_row, override_path, catalog, assets).ok()
        } else {
            restore_descendant_baselines_into_parent(
                target_row,
                override_path,
                &descendants,
                override_baselines,
                catalog,
                assets,
            )
            .or_else(|| capture_override_baseline(target_row, override_path, catalog, assets).ok())
        };
        if let Some(baseline) = baseline {
            override_baselines.insert(key.clone(), baseline);
        }
    }

    let current_list = catalog
        .components()
        .iter()
        .find(|s| s.id() == override_path.component())
        .and_then(|schema| {
            target_row
                .components
                .get(override_path.component())?
                .value()?
                .read_path_with_schema(override_path.field(), schema)
                .ok()
        });

    let mut seed_patch = KeyedListPatch::default();
    for (child_addr, child_path, child_raw, rest) in child_overrides {
        overrides.remove(&child_addr);
        override_baselines.remove(&child_addr);
        let item_key_and_tail = match rest.split_first() {
            Some((ComponentFieldPathSegment::Key(item_key), tail)) => {
                Some((item_key.clone(), tail))
            }
            Some((ComponentFieldPathSegment::Index(idx), tail)) => current_list
                .as_ref()
                .and_then(|list| key_for_index_in_list(list, &list_shape, *idx))
                .map(|k| (k, tail)),
            _ => None,
        };
        if let Some((item_key, field_tail)) = item_key_and_tail
            && let Ok(val) = decode_override_value(&child_path, &child_raw, catalog, assets)
            && let Some(delta) = build_single_key_patch(&list_shape, item_key, field_tail, val)
        {
            seed_patch = compose_keyed_list_patches(&seed_patch, &delta, &list_shape, None)
                .map_err(|err| {
                    EditorError::PrefabOverride(PrefabOverrideError::KeyedListPatch(
                        key.clone(),
                        Box::new(err),
                    ))
                })?;
        }
    }

    // 3. Compose against any existing `keyed_list_patches` entry at `override_path`.
    let existing_entry = keyed_list_patches.iter().find_map(|(addr, raw_patch)| {
        let existing = parse_addr(addr).ok()?;
        (existing == *override_path).then(|| (addr.clone(), raw_patch.clone()))
    });
    let mut prior = if let Some((existing_addr, existing_raw)) = existing_entry {
        if existing_addr != key {
            keyed_list_patches.remove(&existing_addr);
            if let Some(base) = override_baselines.remove(&existing_addr) {
                override_baselines.entry(key.clone()).or_insert(base);
            }
        }
        decode_keyed_list_patch(
            override_path,
            &existing_addr,
            &existing_raw,
            catalog,
            assets,
        )?
        .1
    } else {
        KeyedListPatch::default()
    };

    if !seed_patch.is_empty() {
        prior =
            compose_keyed_list_patches(&prior, &seed_patch, &list_shape, None).map_err(|err| {
                EditorError::PrefabOverride(PrefabOverrideError::KeyedListPatch(
                    key.clone(),
                    Box::new(err),
                ))
            })?;
    }

    let composed = if prior.is_empty() {
        patch_remapped.clone()
    } else {
        compose_keyed_list_patches(&prior, patch_remapped, &list_shape, Some(resulting_list))
            .map_err(|err| {
                EditorError::PrefabOverride(PrefabOverrideError::KeyedListPatch(
                    key.clone(),
                    Box::new(err),
                ))
            })?
    };

    if composed.is_empty() {
        keyed_list_patches.remove(&key);
        override_baselines.remove(&key);
    } else {
        let raw_patch = encode_keyed_list_patch(override_path, &key, &composed, catalog, assets)?;
        keyed_list_patches.insert(key, raw_patch);
    }
    Ok(())
}

fn write_override(
    scene: &mut SceneDocument,
    instance: EntityUuid,
    path: &PrefabOverridePath,
    expanded: &ExpandedScene,
    registry: &EditorRegistry,
    value: &ComponentValue,
) -> Result<(), EditorError> {
    let catalog = registry.catalog();
    let assets = scene.assets.clone();
    let target_row = expanded.resolve_target(instance, path.child_path());
    let inst = instance_mut(scene, instance)?;
    write_override_into_maps(
        &mut inst.overrides,
        &mut inst.override_baselines,
        &mut inst.keyed_list_patches,
        target_row,
        |address| expanded.parse_override(instance, address, catalog),
        path,
        value,
        catalog,
        &assets,
    )
}

pub(super) fn remap_references(
    value: &mut ComponentValue,
    map: &mut impl FnMut(EntityUuid) -> Result<EntityUuid, EditorError>,
) -> Result<(), EditorError> {
    match value {
        ComponentValue::EntityReference(reference) => *reference = map(*reference)?,
        ComponentValue::List(items) => {
            for item in items {
                remap_references(item, map)?;
            }
        }
        ComponentValue::Map(items) => {
            for item in items.values_mut() {
                remap_references(item, map)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn copy_asset_aliases(
    upstream: &mut SceneDocument,
    scene: &SceneDocument,
    value: &ComponentValue,
    shape: Option<&ComponentValueShape>,
) {
    visit_assets(value, shape, &mut |id| {
        if let Some(asset) = scene.assets.values().find(|asset| asset.id == id) {
            declare_asset(&mut upstream.assets, asset.clone());
        }
    });
}

/// A missing mount identifies the variant's inheritance edge.
pub(super) fn prefab_edges(
    scene: &SceneDocument,
) -> impl Iterator<Item = (Option<EntityUuid>, AssetId)> + '_ {
    authored_rows(scene)
        .filter_map(|row| Some((Some(row.id), row.prefab.as_ref()?.asset)))
        .chain(
            scene
                .variant
                .iter()
                .map(|variant| (None, variant.base_prefab)),
        )
}

pub(crate) fn prefab_references(scene: &SceneDocument) -> impl Iterator<Item = AssetId> + '_ {
    prefab_edges(scene).map(|(_, asset)| asset)
}

pub(super) fn authored_rows(scene: &SceneDocument) -> impl Iterator<Item = &SceneEntity> {
    scene
        .entities
        .iter()
        .chain(scene.variant.iter().flat_map(|v| &v.added_children))
}

pub(super) fn visit_override_assets(
    scene: &SceneDocument,
    registry: &EditorRegistry,
    mut visit: impl FnMut(&str, nara_asset::AssetRef),
) -> bool {
    let catalog = registry.catalog();
    let mut complete = true;
    let overrides = authored_rows(scene)
        .filter_map(|row| row.prefab.as_ref().map(|p| &p.overrides))
        .chain(scene.variant.iter().map(|v| &v.overrides));
    for (address, raw) in overrides.flatten() {
        if let Ok(path) = PrefabOverridePath::parse(address, catalog)
            && let Ok(shape) = path.value_shape(catalog)
            && let Ok(value) = decode_override_value(&path, raw, catalog, &scene.assets)
        {
            complete &=
                super::edits::walk_asset_references(&value, shape.as_deref(), &mut |reference| {
                    visit(address, reference);
                    true
                });
        } else {
            complete = false;
        }
    }
    let patches = authored_rows(scene)
        .filter_map(|row| row.prefab.as_ref().map(|p| &p.keyed_list_patches))
        .chain(scene.variant.iter().map(|v| &v.keyed_list_patches));
    for (address, raw_patch) in patches.flatten() {
        if let Ok(path) = PrefabOverridePath::parse(address, catalog)
            && let Ok((list_shape, decoded)) =
                decode_keyed_list_patch(&path, address, raw_patch, catalog, &scene.assets)
        {
            let item_shape = match &list_shape {
                ComponentValueShape::KeyedList { item, .. } => Some(item.as_ref()),
                _ => None,
            };
            for ins in &decoded.insert {
                complete &=
                    super::edits::walk_asset_references(&ins.value, item_shape, &mut |reference| {
                        visit(address, reference);
                        true
                    });
            }
            for fields in decoded.patch.values() {
                for value in fields.values() {
                    complete &=
                        super::edits::walk_asset_references(value, None, &mut |reference| {
                            visit(address, reference);
                            true
                        });
                }
            }
        } else {
            complete = false;
        }
    }
    complete
}

pub(super) fn collect_authored_assets(
    scene: &SceneDocument,
    registry: &EditorRegistry,
    referenced: &mut BTreeSet<AssetId>,
) {
    referenced.extend(prefab_references(scene));
    visit_override_assets(scene, registry, |_, reference| match reference {
        nara_asset::AssetRef::StableId(id) => {
            referenced.insert(id);
        }
        nara_asset::AssetRef::Product(product) => {
            referenced.insert(product.source_id());
        }
        nara_asset::AssetRef::Path(_) => {}
    });
    let mut collect = |id| {
        referenced.insert(id);
    };
    for row in authored_rows(scene) {
        let added = row
            .prefab
            .iter()
            .flat_map(|prefab| &prefab.added_components);
        for (id, record) in row.components.iter().chain(added) {
            let Some(schema) = registry
                .schema(id)
                .filter(|schema| schema.version() == record.version())
            else {
                continue;
            };
            if let Some(value) = record.value() {
                for field in schema.fields() {
                    if let Some(item) = value.get_path(field.path()).ok().or(field.default_value())
                    {
                        visit_assets(item, Some(field.shape()), &mut collect);
                    }
                }
            }
        }
    }
}

fn visit_assets(
    value: &ComponentValue,
    shape: Option<&ComponentValueShape>,
    visit: &mut impl FnMut(AssetId),
) {
    super::edits::walk_asset_references(value, shape, &mut |reference| {
        match reference {
            nara_asset::AssetRef::StableId(id) => visit(id),
            nara_asset::AssetRef::Product(product) => visit(product.source_id()),
            nara_asset::AssetRef::Path(_) => {}
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use nara_asset::{AssetProductRef, AssetRef, ImportedProductId};
    use nara_reflect::{AssetReferenceDemand, encode_asset_reference_value};

    use super::*;

    #[test]
    fn nested_product_references_copy_the_source_alias_to_the_prefab() {
        let mut scene = SceneDocument::new("bcbaa580-417c-4e5b-93ba-dcbe4686c58c".parse().unwrap());
        let source = "26c27aed-2c06-44ce-9432-3317fb04f8d4".parse().unwrap();
        let product =
            ImportedProductId::parse_subproduct("27ce4674-75a9-5770-9a32-cffda4f71946").unwrap();
        let reference = AssetRef::product(AssetProductRef::new(source, product));
        let selection =
            ComponentValue::List(vec![encode_asset_reference_value(&reference).unwrap()]);
        let alias = SceneAssetRecord {
            id: source,
            hint: nara_core::vfs::VfsPath::new("robot.glb").unwrap(),
        };
        scene.assets.insert("r".into(), alias.clone());
        let mut prefab =
            SceneDocument::new("bae91b8d-27b2-4291-962f-7f452ad9b5e4".parse().unwrap());
        let shape = ComponentValueShape::list(ComponentValueShape::asset_ref(
            AssetReferenceDemand::Immediate,
        ));
        copy_asset_aliases(&mut prefab, &scene, &selection, Some(&shape));
        assert_eq!(prefab.assets.values().collect::<Vec<_>>(), [&alias]);
    }
}

#[cfg(test)]
#[test]
fn active_variant_asset_sets_and_omitted_defaults_are_checked_and_visited() {
    use nara_asset::AssetRef;
    use nara_reflect::{
        AssetReferenceDemand, ComponentEnumVariant, ComponentShapeMember,
        encode_asset_reference_value,
    };

    let default_id = "26c27aed-2c06-44ce-9432-3317fb04f8d4".parse().unwrap();
    let selected_id = "bcbaa580-417c-4e5b-93ba-dcbe4686c58c".parse().unwrap();
    let asset = ComponentValueShape::asset_ref(AssetReferenceDemand::Immediate);
    let mut default = ComponentShapeMember::new("default", asset.clone());
    default.default_value = Some(ComponentValue::AssetReference(default_id));
    let selection = ComponentShapeMember::new("selected", ComponentValueShape::set(asset));
    let shape = ComponentValueShape::enum_variants([ComponentEnumVariant {
        name: "Show".into(),
        discriminant: 1,
        payload: Some(ComponentValueShape::record_members([default, selection])),
    }]);
    let value = |asset| {
        ComponentValue::map([(
            "Show",
            ComponentValue::map([("selected", ComponentValue::List(vec![asset]))]),
        )])
    };
    let authored = value(ComponentValue::AssetReference(selected_id));
    assert!(super::edits::contains_compact_assets(&shape, &authored));
    let mut assets = BTreeSet::new();
    visit_assets(&authored, Some(&shape), &mut |id| {
        assets.insert(id);
    });
    assert_eq!(assets, BTreeSet::from([default_id, selected_id]));
    let path = AssetRef::path("unresolved.png").unwrap();
    let authored = value(encode_asset_reference_value(&path).unwrap());
    assert!(!super::edits::contains_compact_assets(&shape, &authored));
}
