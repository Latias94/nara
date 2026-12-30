use super::*;

fn build_single_key_patch(
    list_shape: &ComponentValueShape,
    path: &[ComponentFieldPathSegment],
    current: impl FnOnce(u32, &str) -> Option<ComponentPropertyKey>,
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
    let (segment, field_tail) = path.split_first()?;
    let item_key = match segment {
        ComponentFieldPathSegment::Key(key) => key.clone(),
        ComponentFieldPathSegment::Index(index) => current(*index, &key_member.name)?,
        _ => return None,
    };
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

fn key_at(list: &ComponentValue, index: u32, member: &str) -> Option<ComponentPropertyKey> {
    let value = list.as_list()?.get(index as usize)?.get(member)?;
    ComponentPropertyKey::from_value(value.into())
}

fn compose(
    address: &str,
    prior: &KeyedListPatch,
    delta: &KeyedListPatch,
    shape: &ComponentValueShape,
    base: Option<&ComponentValue>,
    result: Option<&ComponentValue>,
) -> Result<KeyedListPatch, EditorError> {
    compose_keyed_list_patches(prior, delta, shape, base, result).map_err(|err| {
        EditorError::PrefabOverride(PrefabOverrideError::KeyedListPatch(
            address.to_owned(),
            Box::new(err),
        ))
    })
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

fn relative_field<'a>(
    child: &'a PrefabOverridePath,
    parent: &PrefabOverridePath,
) -> Option<&'a [ComponentFieldPathSegment]> {
    if child.child_path() != parent.child_path() || child.component() != parent.component() {
        return None;
    }
    child
        .field()
        .segments()
        .strip_prefix(parent.field().segments())
}

impl OverrideContext<'_> {
    fn ancestor<T>(
        &self,
        values: &BTreeMap<String, T>,
        path: &PrefabOverridePath,
    ) -> Option<(String, PrefabOverridePath)> {
        values.keys().find_map(|address| {
            let parent = self.scope.parse(address, self.catalog).ok()?;
            (!relative_field(path, &parent)?.is_empty()).then(|| (address.clone(), parent))
        })
    }

    fn overlapping<'a>(
        &self,
        addresses: impl Iterator<Item = &'a String>,
        path: &PrefabOverridePath,
    ) -> Vec<(String, PrefabOverridePath)> {
        addresses
            .filter_map(|address| {
                let child = self.scope.parse(address, self.catalog).ok()?;
                relative_field(&child, path)?;
                Some((address.clone(), child))
            })
            .collect()
    }

    fn preserve_baseline(
        &self,
        baselines: &mut BTreeMap<String, OverrideBaseline>,
        key: &str,
        path: &PrefabOverridePath,
        row: Option<&SceneEntity>,
        overlaps: &[(String, PrefabOverridePath)],
    ) {
        if baselines.contains_key(key) {
            return;
        }
        // An alias may already own the baseline. Otherwise reconstruct the parent
        // before removing any child values, including sparse list patches.
        let alias = overlaps
            .iter()
            .find(|(_, p)| p.field() == path.field())
            .and_then(|(addr, _)| baselines.get(addr))
            .cloned();
        let baseline = alias.or_else(|| {
            let row = row?;
            if overlaps.iter().any(|(_, p)| p.field() != path.field())
                && let Some(base) = restore_descendant_baselines_into_parent(
                    row,
                    path,
                    overlaps,
                    baselines,
                    self.catalog,
                    self.assets,
                )
            {
                return Some(base);
            }
            capture_override_baseline(row, path, self.catalog, self.assets).ok()
        });
        if let Some(base) = baseline {
            baselines.insert(key.to_owned(), base);
        }
    }

    fn current_list(&self, row: &SceneEntity, path: &PrefabOverridePath) -> Option<ComponentValue> {
        let schema = self
            .catalog
            .components()
            .iter()
            .find(|s| s.id() == path.component())?;
        row.components
            .get(path.component())?
            .value()?
            .read_path_with_schema(path.field(), schema)
            .ok()
    }
}

/// Normalize parent, child and keyed-list overrides for both storage scopes.
pub(super) fn write_override_into_maps(
    OverrideMaps {
        overrides,
        override_baselines,
        keyed_list_patches,
    }: OverrideMaps<'_>,
    target_row: Option<&SceneEntity>,
    context: OverrideContext<'_>,
    path: &PrefabOverridePath,
    value: &ComponentValue,
) -> Result<(), EditorError> {
    let OverrideContext {
        catalog, assets, ..
    } = context;
    // Fold field edits under a keyed list into its existing delta.
    if let Some((patch_addr, pp)) = context.ancestor(keyed_list_patches, path) {
        let rest = &path.field().segments()[pp.field().segments().len()..];
        let (list_shape, existing_patch) = decode_keyed_list_patch(
            &pp,
            &patch_addr,
            &keyed_list_patches[&patch_addr],
            catalog,
            assets,
        )?;
        let current =
            |index, name: &str| key_at(&context.current_list(target_row?, &pp)?, index, name);
        if let Some(delta) = build_single_key_patch(&list_shape, rest, current, value.clone()) {
            let composed = compose(
                &patch_addr,
                &existing_patch,
                &delta,
                &list_shape,
                None,
                None,
            )?;
            let encoded = encode_keyed_list_patch(&pp, &patch_addr, &composed, catalog, assets)?;
            keyed_list_patches.insert(patch_addr, encoded);
            return Ok(());
        }
    }

    // 2. If a parent field already has an override, update the nested value within that override
    //    so a change to one channel cannot discard other explicitly set channels.
    if let Some((key, parent)) = context.ancestor(overrides, path) {
        let mut replacement = decode_override_value(&parent, &overrides[&key], catalog, assets)?;
        let rest_path = ComponentFieldPath::new(
            path.field().segments()[parent.field().segments().len()..]
                .iter()
                .cloned(),
        );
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

    let overlaps = context.overlapping(overrides.keys().chain(keyed_list_patches.keys()), path);
    context.preserve_baseline(override_baselines, &canonical, path, target_row, &overlaps);
    for (addr, _) in overlaps {
        overrides.remove(&addr);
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
pub(super) fn store_keyed_list_patch_into_maps(
    maps: OverrideMaps<'_>,
    target_row: &SceneEntity,
    context: OverrideContext<'_>,
    override_path: &PrefabOverridePath,
    patch_remapped: &KeyedListPatch,
    resulting_list: &ComponentValue,
) -> Result<(), EditorError> {
    let OverrideContext {
        scope,
        catalog,
        assets,
    } = context;
    let parse_addr = |address: &str| scope.parse(address, catalog);
    let key = override_path.canonical_key(catalog);

    // 1. If an explicit whole-list or ancestor override already covers `override_path`, update it
    //    in place instead of creating an overlapping override + keyed_list_patch pair.
    let has_covering_override = maps.overrides.keys().any(|addr| {
        parse_addr(addr).is_ok_and(|parent| relative_field(override_path, &parent).is_some())
    });
    if has_covering_override {
        return write_override_into_maps(
            maps,
            Some(target_row),
            context,
            override_path,
            resulting_list,
        );
    }
    let OverrideMaps {
        overrides,
        override_baselines,
        keyed_list_patches,
    } = maps;

    let (list_shape, _) = decode_keyed_list_patch(
        override_path,
        &key,
        &RawKeyedListPatch::default(),
        catalog,
        assets,
    )?;

    // Normalize equivalent addresses before capturing a baseline from the patched row.
    let equivalent = |addr: &&String| parse_addr(addr).is_ok_and(|p| p == *override_path);
    let aliases: Vec<_> = override_baselines
        .keys()
        .filter(equivalent)
        .filter(|addr| **addr != key)
        .cloned()
        .collect();
    for alias in aliases {
        if let Some(base) = override_baselines.remove(&alias) {
            override_baselines.entry(key.clone()).or_insert(base);
        }
    }
    let addresses: Vec<_> = keyed_list_patches
        .keys()
        .filter(equivalent)
        .cloned()
        .collect();
    let mut prior = KeyedListPatch::default();
    for addr in addresses {
        let Some(raw) = keyed_list_patches.remove(&addr) else {
            continue;
        };
        let (_, patch) = decode_keyed_list_patch(override_path, &addr, &raw, catalog, assets)?;
        prior = if prior.is_empty() {
            patch
        } else {
            compose(&key, &prior, &patch, &list_shape, None, None)?
        };
    }

    // 2. Absorb any strict child overrides under `override_path` from `overrides` into `seed_patch`
    //    and recover the un-overridden base list baseline BEFORE removing child baselines.
    let child_overrides = context.overlapping(overrides.keys(), override_path);
    context.preserve_baseline(
        override_baselines,
        &key,
        override_path,
        Some(target_row),
        &child_overrides,
    );
    let current_list = context.current_list(target_row, override_path);
    let mut seed_patch = KeyedListPatch::default();
    for (child_addr, child_path) in child_overrides {
        let rest = &child_path.field().segments()[override_path.field().segments().len()..];
        let Some(child_raw) = overrides.remove(&child_addr) else {
            continue;
        };
        override_baselines.remove(&child_addr);
        let current = |index, name: &str| key_at(current_list.as_ref()?, index, name);
        if let Ok(val) = decode_override_value(&child_path, &child_raw, catalog, assets)
            && let Some(delta) = build_single_key_patch(&list_shape, rest, current, val)
        {
            seed_patch = compose(&key, &seed_patch, &delta, &list_shape, None, None)?;
        }
    }

    if !seed_patch.is_empty() {
        prior = compose(&key, &prior, &seed_patch, &list_shape, None, None)?;
    }

    let composed = if prior.is_empty() {
        patch_remapped.clone()
    } else {
        // A stored baseline can predate an upstream edit. Only use it as the base when
        // replaying the prior layer reproduces the current list in authoring coordinates.
        let base = override_baselines
            .get(&key)
            .filter(|b| !b.removed)
            .and_then(|b| b.value.as_ref())
            .and_then(|raw| decode_override_value(override_path, raw, catalog, assets).ok())
            .filter(|base| {
                let Some(current) = current_list.as_ref().and_then(|v| scope.remap(v).ok()) else {
                    return false;
                };
                prior
                    .validate_and_apply(base, &list_shape)
                    .is_ok_and(|value| nara_reflect::same_representation(&value, &current))
            });
        compose(
            &key,
            &prior,
            patch_remapped,
            &list_shape,
            base.as_ref(),
            Some(resulting_list),
        )?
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
