use std::collections::{BTreeMap, BTreeSet};

use nara_core::EntityUuid;
use nara_reflect::{ComponentTypeId, ComponentValue, validate_component_value};
use nara_scene::authoring::{
    OverrideBaseline, RawKeyedListPatch, RawRon, SceneComponent, SceneDocument, SceneEntity,
    prefab::{
        PrefabOverridePath, PrefabVariant, decode_keyed_list_patch, decode_override_value,
        encode_keyed_list_patch, encode_override_value,
    },
};

use super::{AssetBindings, AssetPatch, ScenePatch, VariantPatch};
use crate::{
    EditorRegistry,
    document::{EditorError, prefabs, row_index},
};

impl ScenePatch {
    pub(super) fn capture_aliases(&mut self, assets: &AssetBindings) {
        if self.assets.is_none()
            && !assets.is_empty()
            && (self.after.iter().any(has_raw_payload)
                || self
                    .variant
                    .as_ref()
                    .and_then(|v| v.after.as_ref())
                    .is_some_and(variant_has_raw_payload))
        {
            self.unchanged_aliases = Some(assets.clone().into());
        }
    }

    pub(super) fn rebased_redo(
        &self,
        scene: &SceneDocument,
        registry: &EditorRegistry,
    ) -> Result<Self, EditorError> {
        if let Some(stroke) = &self.tiles {
            use nara_reflect::Schema;
            use nara_scene::components::TilemapSource;
            let entity = stroke.entity;
            let conflict = || EditorError::RedoComponentConflict {
                entity,
                component: ComponentTypeId::new(TilemapSource::COMPONENT_ID),
            };
            let index = row_index(scene, entity).ok_or(EditorError::MissingEntity(entity))?;
            let map = scene.entities[index]
                .typed::<TilemapSource>()
                .ok()
                .flatten()
                .ok_or_else(conflict)?;
            if (map.width, map.height) != stroke.extent
                || (map.origin_x, map.origin_y) != stroke.origin
                || map.tileset != stroke.tileset
                || map.validate().is_err()
            {
                return Err(conflict());
            }
            // A different disk value at a touched cell becomes the new Undo value.
            let mut rebased = (**stroke).clone();
            rebased.originals.retain(|&index, old| {
                *old = map.cells.0[index];
                *old != stroke.value
            });
            return Ok(Self::tiles(rebased));
        }
        let before: BTreeMap<_, _> = self.before.iter().map(|row| (row.id, row)).collect();
        let target: BTreeMap<_, _> = self.after.iter().map(|row| (row.id, row)).collect();
        let merged_assets = self
            .assets
            .as_ref()
            .map(|assets| merge_assets(assets, &scene.assets))
            .transpose()?;
        let new_assets = merged_assets.as_ref().unwrap_or(&scene.assets);
        let authored_assets = self
            .assets
            .as_ref()
            .map(|assets| &assets.after)
            .or(self.unchanged_aliases.as_deref());
        let alias_scope = authored_assets.and_then(|authored| {
            authored.iter().find_map(|(alias, asset)| {
                (new_assets.get(alias).map(|entry| entry.id) != Some(asset.id)).then_some((
                    AliasScope {
                        registry,
                        authored_assets: authored,
                        new_assets,
                    },
                    alias,
                ))
            })
        });
        let mut patch = Self::default();
        for &id in &self.entities {
            let current = row_index(scene, id).map(|index| &scene.entities[index]);
            let before = before.get(&id).copied();
            let target = target.get(&id).copied();
            if before == target {
                continue;
            }
            let mut merged = match (before, target, current) {
                (Some(before), Some(target), Some(current)) => {
                    Some(merge_row(before, target, current, registry)?)
                }
                (Some(_), Some(_), None) => return Err(EditorError::MissingEntity(id)),
                (_, target, _) => target.cloned(),
            };
            if let Some((scope, alias)) = alias_scope
                && let Some((target, merged)) = target.zip(merged.as_mut())
            {
                scope
                    .row(before, target, merged)
                    .map_err(|()| EditorError::RedoAssetAliasConflict(alias.clone()))?;
            }
            if current != merged.as_ref() {
                if before.is_none() && current.is_some() {
                    return Err(EditorError::DuplicateEntity(id));
                }
                patch.entities.insert(id);
                patch.before.extend(current.cloned());
                patch.after.extend(merged);
            }
        }
        if let Some(variant_patch) = &self.variant {
            let mut merged_variant = merge_variant(
                variant_patch.before.as_ref(),
                variant_patch.after.as_ref(),
                scene.variant.as_ref(),
                registry,
            )?;
            if let Some((scope, alias)) = alias_scope
                && let Some((target_v, merged_v)) =
                    variant_patch.after.as_ref().zip(merged_variant.as_mut())
            {
                scope
                    .variant(variant_patch.before.as_ref(), target_v, merged_v)
                    .map_err(|()| EditorError::RedoAssetAliasConflict(alias.clone()))?;
            }
            if scene.variant != merged_variant {
                patch.variant = Some(Box::new(VariantPatch {
                    before: scene.variant.clone(),
                    after: merged_variant,
                }));
            }
        }
        if let Some(merged) = merged_assets.filter(|merged| *merged != scene.assets) {
            patch.assets = Some(AssetPatch {
                before: scene.assets.clone(),
                after: merged,
            });
        }
        Ok(patch)
    }
}

fn merge_map<K: Ord + Clone, V: Clone + PartialEq>(
    before: &BTreeMap<K, V>,
    target: &BTreeMap<K, V>,
    current: &mut BTreeMap<K, V>,
) {
    for (key, _, value) in map_changes(before, target) {
        set_entry(current, key, value);
    }
}

fn merge_set<K: Ord + Clone>(
    before: &BTreeSet<K>,
    target: &BTreeSet<K>,
    current: &mut BTreeSet<K>,
) {
    for key in before.difference(target) {
        current.remove(key);
    }
    current.extend(target.difference(before).cloned());
}

fn merge_variant(
    before: Option<&PrefabVariant>,
    target: Option<&PrefabVariant>,
    current: Option<&PrefabVariant>,
    registry: &EditorRegistry,
) -> Result<Option<PrefabVariant>, EditorError> {
    if before == target {
        return Ok(current.cloned());
    }
    match (before, target, current) {
        (Some(before), Some(target), Some(current))
            if before.base_prefab == target.base_prefab
                && current.base_prefab == before.base_prefab =>
        {
            let mut merged = current.clone();
            merge_map(&before.overrides, &target.overrides, &mut merged.overrides);
            merge_map(
                &before.override_baselines,
                &target.override_baselines,
                &mut merged.override_baselines,
            );
            merge_map(
                &before.keyed_list_patches,
                &target.keyed_list_patches,
                &mut merged.keyed_list_patches,
            );
            merge_set(
                &before.removed_children,
                &target.removed_children,
                &mut merged.removed_children,
            );
            fn index(row: &SceneEntity) -> (EntityUuid, &SceneEntity) {
                (row.id, row)
            }
            let before_rows: BTreeMap<_, _> = before.added_children.iter().map(index).collect();
            let target_rows: BTreeMap<_, _> = target.added_children.iter().map(index).collect();
            let mut children: BTreeMap<_, _> = merged
                .added_children
                .into_iter()
                .map(|r| (r.id, r))
                .collect();
            for (&id, from, to) in map_changes(&before_rows, &target_rows) {
                match (from, to, children.get_mut(&id)) {
                    (Some(b), Some(t), Some(row)) => *row = merge_row(b, t, row, registry)?,
                    (Some(_), Some(_), None) => return Err(EditorError::MissingEntity(id)),
                    (None, Some(_), Some(_)) => return Err(EditorError::DuplicateEntity(id)),
                    (_, Some(t), None) => {
                        children.insert(id, (*t).clone());
                    }
                    (_, None, _) => {
                        children.remove(&id);
                    }
                }
            }
            merged.added_children = children.into_values().collect();
            Ok(Some(merged))
        }
        (before, target, current) if current == before || current == target => Ok(target.cloned()),
        _ => Err(EditorError::StalePrefabOverride),
    }
}

fn merge_row(
    before: &SceneEntity,
    target: &SceneEntity,
    current: &SceneEntity,
    registry: &EditorRegistry,
) -> Result<SceneEntity, EditorError> {
    let mut merged = current.clone();
    if before.name != target.name {
        merged.name.clone_from(&target.name);
    }
    if before.parent != target.parent {
        merged.parent = target.parent;
    }
    let merge_components =
        |before, target, current| merge_components(merged.id, registry, before, target, current);
    merge_components(
        &before.components,
        &target.components,
        &mut merged.components,
    )?;

    if before.prefab == target.prefab {
        return Ok(merged);
    }
    match (&before.prefab, &target.prefab, &mut merged.prefab) {
        (Some(before), Some(target), current) if before.asset == target.asset => {
            let current = current
                .as_mut()
                .filter(|instance| instance.asset == before.asset)
                .ok_or(EditorError::StalePrefabOverride)?;
            merge_map(&before.overrides, &target.overrides, &mut current.overrides);
            merge_map(
                &before.override_baselines,
                &target.override_baselines,
                &mut current.override_baselines,
            );
            merge_map(
                &before.keyed_list_patches,
                &target.keyed_list_patches,
                &mut current.keyed_list_patches,
            );
            merge_set(
                &before.removed_components,
                &target.removed_components,
                &mut current.removed_components,
            );
            merge_components(
                &before.added_components,
                &target.added_components,
                &mut current.added_components,
            )?;
        }
        (before, target, current) if current == before || current == target => {
            current.clone_from(target);
        }
        _ => return Err(EditorError::StalePrefabOverride),
    }
    Ok(merged)
}

type Components = BTreeMap<ComponentTypeId, SceneComponent>;

fn merge_components(
    entity: EntityUuid,
    registry: &EditorRegistry,
    before: &Components,
    target: &Components,
    current: &mut Components,
) -> Result<(), EditorError> {
    for (component, before, target) in map_changes(before, target) {
        let actual = current.get_mut(component);
        if actual.as_deref() == target {
            continue;
        }
        if actual.as_deref() == before {
            set_entry(current, component, target);
            continue;
        }
        let conflict = || EditorError::RedoComponentConflict {
            entity,
            component: component.clone(),
        };
        let (
            Some(SceneComponent::Known {
                version: base,
                value: before,
            }),
            Some(SceneComponent::Known {
                version: next,
                value: target,
            }),
            Some(SceneComponent::Known { version, value }),
        ) = (before, target, actual)
        else {
            return Err(conflict());
        };
        if base != version || next != version {
            return Err(conflict());
        }
        merge_fields(before, target, value).map_err(|()| conflict())?;
        if let Some(schema) = registry
            .draft_catalog()
            .get(component.as_str())
            .filter(|schema| schema.version() == *version)
        {
            validate_component_value(schema, &*value)?;
        }
    }
    Ok(())
}

fn merge_fields(
    before: &ComponentValue,
    target: &ComponentValue,
    current: &mut ComponentValue,
) -> Result<(), ()> {
    use ComponentValue::*;

    if before == target || current == target {
        return Ok(());
    }
    if current == before {
        current.clone_from(target);
        return Ok(());
    }
    let kind = current.kind();
    match (before, target, current) {
        (Map(before), Map(target), Map(current)) => {
            for (key, before, target) in map_changes(before, target) {
                let actual = current.get_mut(key);
                match (before, target, actual) {
                    (Some(before), Some(target), Some(actual)) => {
                        merge_fields(before, target, actual)?
                    }
                    (before, target, actual) if actual.as_deref() == before => {
                        set_entry(current, key, target)
                    }
                    (_, target, actual) if actual.as_deref() == target => (),
                    _ => return Err(()),
                }
            }
        }
        (
            _,
            _,
            Map(_) | List(_) | PackedU16(_) | PackedU32(_) | PackedI32(_) | PackedF32(_) | Bytes(_),
        ) => {
            // A concurrent collection edit needs stable element identity to merge.
            return Err(());
        }
        (before, target, current) if before.kind() == kind && target.kind() == kind => {
            // An explicit redo wins a concurrent edit to the same scalar field.
            current.clone_from(target);
        }
        _ => return Err(()),
    }
    Ok(())
}

fn merge_assets(patch: &AssetPatch, current: &AssetBindings) -> Result<AssetBindings, EditorError> {
    let mut merged = current.clone();
    let mut collisions = Vec::new();
    for (alias, before, target) in map_changes(&patch.before, &patch.after) {
        let actual_id = current.get(alias).map(|asset| asset.id);
        let before_id = before.map(|asset| asset.id);
        let target_id = target.map(|asset| asset.id);
        if actual_id == target_id && actual_id != before_id {
            continue;
        }
        if actual_id.is_none() || actual_id == before_id {
            set_entry(&mut merged, alias, target);
        } else if let (None, Some(asset)) = (before, target) {
            collisions.push(asset);
        } else {
            return Err(EditorError::RedoAssetAliasConflict(alias.clone()));
        }
    }
    // Reserve the uncontested aliases before allocating suffixes for the declarations that collide.
    for asset in collisions {
        prefabs::declare_asset(&mut merged, asset.clone());
    }
    Ok(merged)
}

fn has_raw_payload(row: &SceneEntity) -> bool {
    row.components
        .values()
        .any(|record| record.value().is_none())
        || row.prefab.as_ref().is_some_and(|mount| {
            !mount.overrides.is_empty()
                || !mount.override_baselines.is_empty()
                || !mount.keyed_list_patches.is_empty()
                || mount
                    .added_components
                    .values()
                    .any(|record| record.value().is_none())
        })
}

fn variant_has_raw_payload(variant: &PrefabVariant) -> bool {
    !variant.overrides.is_empty()
        || !variant.override_baselines.is_empty()
        || !variant.keyed_list_patches.is_empty()
        || variant.added_children.iter().any(has_raw_payload)
}

#[derive(Clone, Copy)]
struct AliasScope<'a> {
    registry: &'a EditorRegistry,
    authored_assets: &'a AssetBindings,
    new_assets: &'a AssetBindings,
}

// Mounts and variants store the same three payloads under different owner types.
macro_rules! rebind_overrides {
    ($scope:ident, $before:ident, $target:ident, $merged:ident) => {{
        $scope.rebind(
            $before.map(|v| &v.overrides),
            &$target.overrides,
            &mut $merged.overrides,
            AliasScope::value,
        )?;
        $scope.rebind(
            $before.map(|v| &v.keyed_list_patches),
            &$target.keyed_list_patches,
            &mut $merged.keyed_list_patches,
            AliasScope::patch,
        )?;
        $scope.rebind(
            $before.map(|v| &v.override_baselines),
            &$target.override_baselines,
            &mut $merged.override_baselines,
            AliasScope::baseline,
        )?;
    }};
}

impl AliasScope<'_> {
    fn rebind<V: PartialEq>(
        &self,
        before: Option<&BTreeMap<String, V>>,
        target: &BTreeMap<String, V>,
        merged: &mut BTreeMap<String, V>,
        encode: impl Fn(&Self, &str, &V) -> Result<Option<V>, ()>,
    ) -> Result<(), ()> {
        for (key, value) in target {
            if before.and_then(|map| map.get(key)) != Some(value)
                && let Some(updated) = encode(self, key, value)?
            {
                merged.insert(key.clone(), updated);
            }
        }
        Ok(())
    }

    fn value(&self, key: &str, raw: &RawRon) -> Result<Option<RawRon>, ()> {
        let catalog = self.registry.catalog();
        let path = PrefabOverridePath::parse(key, catalog).map_err(|_| ())?;
        let value =
            decode_override_value(&path, raw, catalog, self.authored_assets).map_err(|_| ())?;
        if decode_override_value(&path, raw, catalog, self.new_assets)
            .as_ref()
            .ok()
            == Some(&value)
        {
            return Ok(None);
        }
        encode_override_value(&path, &value, catalog, self.new_assets)
            .map(Some)
            .map_err(|_| ())
    }

    fn patch(&self, key: &str, raw: &RawKeyedListPatch) -> Result<Option<RawKeyedListPatch>, ()> {
        let catalog = self.registry.catalog();
        let path = PrefabOverridePath::parse(key, catalog).map_err(|_| ())?;
        let (_, value) = decode_keyed_list_patch(&path, key, raw, catalog, self.authored_assets)
            .map_err(|_| ())?;
        encode_keyed_list_patch(&path, key, &value, catalog, self.new_assets)
            .map(Some)
            .map_err(|_| ())
    }

    fn baseline(
        &self,
        key: &str,
        baseline: &OverrideBaseline,
    ) -> Result<Option<OverrideBaseline>, ()> {
        let Some(raw) = &baseline.value else {
            return Ok(None);
        };
        Ok(self.value(key, raw)?.map(|value| OverrideBaseline {
            value: Some(value),
            ..baseline.clone()
        }))
    }

    fn variant(
        &self,
        before: Option<&PrefabVariant>,
        target: &PrefabVariant,
        merged: &mut PrefabVariant,
    ) -> Result<(), ()> {
        rebind_overrides!(self, before, target, merged);
        let before_children: BTreeMap<_, _> = before
            .into_iter()
            .flat_map(|v| &v.added_children)
            .map(|row| (row.id, row))
            .collect();
        let target_children: BTreeMap<_, _> = target
            .added_children
            .iter()
            .map(|row| (row.id, row))
            .collect();
        for merged_child in &mut merged.added_children {
            if let Some(target_child) = target_children.get(&merged_child.id) {
                self.row(
                    before_children.get(&merged_child.id).copied(),
                    target_child,
                    merged_child,
                )?;
            }
        }
        Ok(())
    }

    fn row(
        &self,
        before: Option<&SceneEntity>,
        target: &SceneEntity,
        merged: &mut SceneEntity,
    ) -> Result<(), ()> {
        let changed_opaque = |before: Option<&Components>, target: &Components| {
            target.iter().any(|(id, record)| {
                record.value().is_none()
                    && before.and_then(|records| records.get(id)) != Some(record)
            })
        };
        if changed_opaque(before.map(|row| &row.components), &target.components) {
            return Err(());
        }
        if let Some(target) = &target.prefab {
            let before = before
                .and_then(|row| row.prefab.as_ref())
                .filter(|before| before.asset == target.asset);
            if changed_opaque(
                before.map(|mount| &mount.added_components),
                &target.added_components,
            ) {
                return Err(());
            }
            let Some(merged) = merged
                .prefab
                .as_mut()
                .filter(|mount| mount.asset == target.asset)
            else {
                return Ok(());
            };
            rebind_overrides!(self, before, target, merged);
        }
        Ok(())
    }
}

fn map_changes<'a, K: Ord, V: PartialEq>(
    before: &'a BTreeMap<K, V>,
    target: &'a BTreeMap<K, V>,
) -> impl Iterator<Item = (&'a K, Option<&'a V>, Option<&'a V>)> {
    before
        .iter()
        .filter_map(|(key, value)| {
            let next = target.get(key);
            (Some(value) != next).then_some((key, Some(value), next))
        })
        .chain(target.iter().filter_map(|(key, value)| {
            (!before.contains_key(key)).then_some((key, None, Some(value)))
        }))
}

fn set_entry<K: Ord + Clone, V: Clone>(map: &mut BTreeMap<K, V>, key: &K, value: Option<&V>) {
    if let Some(value) = value {
        map.insert(key.clone(), value.clone());
    } else {
        map.remove(key);
    }
}
