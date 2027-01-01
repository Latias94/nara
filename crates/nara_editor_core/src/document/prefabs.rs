use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_reflect::{
    ComponentCapability, ComponentFieldPath, ComponentFieldPathError, ComponentFieldPathSegment,
    ComponentPropertyKey, ComponentSchema, ComponentSchemaCatalog, ComponentTypeId, ComponentValue,
    ComponentValueShape, KeyedListPatch, validate_component_value,
};
use nara_scene::authoring::{
    OverrideBaseline, PrefabInstance, RawKeyedListPatch, RawRon, SceneAssetRecord, SceneComponent,
    SceneDocument, SceneEntity,
    prefab::{
        ExpandedScene, MAX_PREFAB_VARIANT_DEPTH, PrefabOverrideError, PrefabOverridePath,
        PrefabVariant, capture_override_baseline, compose_keyed_list_patches,
        decode_keyed_list_patch, decode_override_value, encode_keyed_list_patch,
        encode_override_value, expand_prefab_variant_for_editor, expand_prefabs_for_editor,
    },
};

use super::{EditorError, EditorSession, edits::authored_index, row_index, row_mut};
use crate::{EditorRegistry, collider};

mod apply;
mod destination;
mod overrides;
mod resolve;
mod revert;
use resolve::{
    LayerStep, OverrideOwner, has_local_component, relative_entity, resolve_consumer_entity,
    resolve_layer_chain, resolve_variant_expanded_entity, resolved_root_for_variant, source_path,
    target_row, variant_base,
};
pub(super) use resolve::{
    applied_value_with_catalog, authored_rows, expand_preview, expand_resolving,
    expand_resolving_for_asset, expand_strict, expand_with_asset, override_source_path,
    prefab_edges, projection, resolve_consumer_value, row,
};
pub(crate) use resolve::{authored_mount, prefab_references, variant_relative_path};

use destination::set_record_field;
pub(super) use destination::{Destination, remove_component, set_component};
use overrides::{store_keyed_list_patch_into_maps, write_override_into_maps};
use revert::clear_applied_overrides;
pub(super) use revert::{revert, revert_to_layer};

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

pub(super) struct PreparedMultiLayerApply {
    pub(super) target_asset: AssetId,
    pub(super) target_after: SceneDocument,
    pub(super) intermediate_updates: Vec<(AssetId, SceneDocument)>,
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
        self.overrides_for(entity).unwrap_or_default()
    }

    fn overrides_for(&self, entity: EntityUuid) -> Option<Vec<PrefabFieldOverride>> {
        let expanded = self.expanded_scene()?;
        let scene = &self.document.scene;
        let origin = expanded.provenance.get(&entity);
        let instance = origin.map_or(entity, |o| o.instance);
        let (instance, asset, child_path) = match OverrideOwner::resolve(scene, instance)? {
            OverrideOwner::Mount(index) => {
                let mount = OverrideOwner::mount_at(scene, index)?;
                (instance, mount.asset, Cow::Borrowed(&origin?.child_path))
            }
            OverrideOwner::Variant => {
                let root = resolved_root_for_variant(scene, &self.prefabs)?;
                (
                    root,
                    scene.variant.as_ref()?.base_prefab,
                    Cow::Owned(variant_relative_path(expanded, root, entity)),
                )
            }
        };
        let overrides = consumer_overrides(scene, instance, asset)?;
        Some(
            overrides
                .iter()
                .filter_map(|(address, raw)| {
                    let path = self.parse_override(instance, expanded, address).ok()?;
                    (path.child_path() == child_path.as_slice()).then(|| PrefabFieldOverride {
                        document: scene.id,
                        asset,
                        instance,
                        address: address.clone(),
                        path,
                        raw: raw.clone(),
                    })
                })
                .collect(),
        )
    }

    fn parse_override(
        &self,
        instance: EntityUuid,
        expanded: &ExpandedScene,
        address: &str,
    ) -> Result<PrefabOverridePath, EditorError> {
        let scene = &self.document.scene;
        let path = OverrideScope::consumer(scene, expanded, instance)
            .parse(address, self.registry.catalog())?;
        if OverrideOwner::is_variant(scene, instance)
            && resolve_variant_expanded_entity(expanded, instance, path.child_path()).is_none()
        {
            return Err(EditorError::StalePrefabOverride);
        }
        Ok(path)
    }

    pub fn can_apply_to_prefab(&self, edit: &PrefabFieldOverride) -> bool {
        if self.abandoned_gesture().is_some() {
            return self
                .snapshot_for_background()
                .is_ok_and(|s| s.editable_override(edit).is_ok());
        }
        !self.gesture_active() && self.editable_override(edit).is_ok()
    }

    fn editable_override(
        &self,
        edit: &PrefabFieldOverride,
    ) -> Result<(&ExpandedScene, PrefabOverridePath, ComponentValue), EditorError> {
        let scene = &self.document.scene;
        matching_override(scene, edit)?;
        let expanded = self
            .expanded_scene()
            .ok_or(EditorError::StalePrefabOverride)?;
        let path = self.parse_override(edit.instance, expanded, &edit.address)?;
        check_editable_field(self.registry.editable(path.component())?, path.field())?;
        let value = resolve_consumer_value(
            scene,
            expanded,
            edit.instance,
            &path,
            self.registry.catalog(),
        )?;
        Ok((expanded, path, value))
    }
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

/// A mount addresses references in its own namespace. A variant stores base-relative paths.
#[derive(Clone, Copy)]
enum OverrideScope<'a> {
    Document,
    Mount(&'a ExpandedScene, EntityUuid),
}

impl<'a> OverrideScope<'a> {
    fn consumer(scene: &SceneDocument, expanded: &'a ExpandedScene, instance: EntityUuid) -> Self {
        if OverrideOwner::is_variant(scene, instance) {
            Self::Document
        } else {
            Self::Mount(expanded, instance)
        }
    }

    fn parse(
        self,
        address: &str,
        catalog: &ComponentSchemaCatalog,
    ) -> Result<PrefabOverridePath, PrefabOverrideError> {
        match self {
            Self::Document => PrefabOverridePath::parse(address, catalog),
            Self::Mount(expanded, id) => expanded.parse_override(id, address, catalog),
        }
    }

    fn remap_in_place(self, value: &mut ComponentValue) -> Result<(), EditorError> {
        let Self::Mount(expanded, id) = self else {
            return Ok(());
        };
        remap_references(value, &mut |reference| {
            expanded
                .override_entity_reference(id, reference)
                .ok_or(EditorError::PrefabReferenceScope(reference))
        })
    }

    fn remap(self, value: &ComponentValue) -> Result<Cow<'_, ComponentValue>, EditorError> {
        if matches!(self, Self::Document) {
            return Ok(Cow::Borrowed(value));
        }
        let mut mapped = value.clone();
        self.remap_in_place(&mut mapped)?;
        Ok(Cow::Owned(mapped))
    }

    fn remap_patch(self, patch: &KeyedListPatch) -> Result<Cow<'_, KeyedListPatch>, EditorError> {
        if matches!(self, Self::Document) {
            return Ok(Cow::Borrowed(patch));
        }
        let mut mapped = patch.clone();
        for value in mapped.insert.iter_mut().map(|item| &mut item.value).chain(
            mapped
                .patch
                .values_mut()
                .flat_map(|fields| fields.values_mut()),
        ) {
            self.remap_in_place(value)?;
        }
        Ok(Cow::Owned(mapped))
    }
}

struct OverrideMaps<'a> {
    overrides: &'a mut BTreeMap<String, RawRon>,
    override_baselines: &'a mut BTreeMap<String, OverrideBaseline>,
    keyed_list_patches: &'a mut BTreeMap<String, RawKeyedListPatch>,
}

impl<'a> OverrideMaps<'a> {
    fn variant(v: &'a mut PrefabVariant) -> Self {
        Self {
            overrides: &mut v.overrides,
            override_baselines: &mut v.override_baselines,
            keyed_list_patches: &mut v.keyed_list_patches,
        }
    }
    fn mount(m: &'a mut PrefabInstance) -> Self {
        Self {
            overrides: &mut m.overrides,
            override_baselines: &mut m.override_baselines,
            keyed_list_patches: &mut m.keyed_list_patches,
        }
    }
    fn consumer(scene: &'a mut SceneDocument, instance: EntityUuid) -> Result<Self, EditorError> {
        match OverrideOwner::resolve(scene, instance).ok_or(EditorError::StalePrefabOverride)? {
            OverrideOwner::Mount(index) => {
                let rows = scene
                    .variant
                    .as_mut()
                    .map_or(&mut scene.entities, |v| &mut v.added_children);
                let mount = rows[index]
                    .prefab
                    .as_mut()
                    .ok_or(EditorError::NotPrefabInstance(instance))?;
                Ok(Self::mount(mount))
            }
            OverrideOwner::Variant => scene
                .variant
                .as_mut()
                .map(Self::variant)
                .ok_or(EditorError::StalePrefabOverride),
        }
    }
    fn remove(&mut self, address: &str) {
        self.overrides.remove(address);
        self.override_baselines.remove(address);
    }
}

#[derive(Clone, Copy)]
struct OverrideContext<'a> {
    scope: OverrideScope<'a>,
    catalog: &'a ComponentSchemaCatalog,
    assets: &'a BTreeMap<String, SceneAssetRecord>,
}

pub(super) fn consumer_overrides(
    scene: &SceneDocument,
    instance: EntityUuid,
    asset: AssetId,
) -> Option<&BTreeMap<String, RawRon>> {
    let (actual, overrides) = match OverrideOwner::resolve(scene, instance)? {
        OverrideOwner::Mount(index) => {
            let mount = OverrideOwner::mount_at(scene, index)?;
            (mount.asset, &mount.overrides)
        }
        OverrideOwner::Variant => {
            let variant = scene.variant.as_ref()?;
            (variant.base_prefab, &variant.overrides)
        }
    };
    (actual == asset).then_some(overrides)
}

pub(super) fn redo_overrides<'a>(
    scene: &'a SceneDocument,
    expanded: &'a ExpandedScene,
    instance: EntityUuid,
    asset: AssetId,
    catalog: &'a ComponentSchemaCatalog,
) -> Result<impl Iterator<Item = PrefabOverridePath> + 'a, EditorError> {
    let scope = OverrideScope::consumer(scene, expanded, instance);
    Ok(consumer_overrides(scene, instance, asset)
        .ok_or(EditorError::PrefabApplyTargetChanged)?
        .keys()
        .filter_map(move |key| scope.parse(key, catalog).ok()))
}

fn matching_override(scene: &SceneDocument, edit: &PrefabFieldOverride) -> Result<(), EditorError> {
    if scene.id != edit.document
        || consumer_overrides(scene, edit.instance, edit.asset)
            .and_then(|overrides| overrides.get(&edit.address))
            != Some(&edit.raw)
    {
        return Err(EditorError::StalePrefabOverride);
    }
    Ok(())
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

pub(super) fn visit_override_assets(
    scene: &SceneDocument,
    registry: &EditorRegistry,
    mut visit: impl FnMut(&str, nara_asset::AssetRef),
) -> bool {
    let catalog = registry.draft_catalog();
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
