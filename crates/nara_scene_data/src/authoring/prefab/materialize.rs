use super::*;
fn same_target_and_overlap(left: &PrefabOverridePath, right: &PrefabOverridePath) -> bool {
    left.child_path() == right.child_path()
        && left.component() == right.component()
        && paths_overlap(left.field(), right.field())
}

fn build_single_key_patch(
    list_shape: &ComponentValueShape,
    item_key: ComponentPropertyKey,
    field_tail: &[ComponentFieldPathSegment],
    value: ComponentValue,
) -> Option<KeyedListPatch> {
    let KeyedListDescriptor {
        members,
        key: key_member,
        ..
    } = KeyedListDescriptor::new(list_shape)?;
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

pub(super) fn materialize_forwarded_edits(
    mount: &mut crate::authoring::PrefabInstance,
    overrides: &BTreeMap<String, RawRon>,
    keyed_list_patches: &BTreeMap<String, RawKeyedListPatch>,
    schemas: &ComponentSchemaCatalog,
    assets: &BTreeMap<String, SceneAssetRecord>,
    budget: &budget::Budget,
    mounted_value: &mut MountedValue<'_>,
) -> Result<(), PrefabVariantError> {
    // A baseline identifies a logical field, independent of its serialized delimiter.
    let mut baselines = BTreeMap::new();
    for (key, baseline) in std::mem::take(&mut mount.override_baselines) {
        if let Ok(path) = PrefabOverridePath::parse(&key, schemas) {
            if baselines.insert(path, baseline).is_some() {
                return Err(PrefabVariantError::field(
                    &key,
                    PrefabOverrideError::OverlappingField(key.clone()),
                ));
            }
        } else {
            mount.override_baselines.insert(key, baseline);
        }
    }
    // 1. Materialize scalar/field overrides cleanly, respecting prefix overlaps, ancestor folding,
    //    and existing keyed_list_patches on the base mount.
    for (sub_addr, raw) in overrides {
        let invalid = |err| PrefabVariantError::field(sub_addr, err);
        let sub_path = PrefabOverridePath::parse(sub_addr, schemas).ok();

        // Check if an existing base-mount keyed_list_patch is a strict ancestor of `sub_addr`.
        if let Some(ref sp) = sub_path {
            let ancestor_patch = mount.keyed_list_patches.iter().find_map(|(p_addr, p_raw)| {
                let pp = PrefabOverridePath::parse(p_addr, schemas).ok()?;
                if pp.child_path() == sp.child_path() && pp.component() == sp.component() {
                    let rest = sp.field().segments().strip_prefix(pp.field().segments())?;
                    if !rest.is_empty() {
                        return Some((p_addr.clone(), pp, p_raw, rest.to_vec()));
                    }
                }
                None
            });
            if let Some((p_addr, pp, p_raw, rest)) = ancestor_patch {
                let Some((ComponentFieldPathSegment::Key(item_key), field_tail)) =
                    rest.split_first()
                else {
                    return Err(invalid(PrefabOverrideError::OverlappingKeyedListPatch {
                        patch: p_addr,
                        override_address: sub_addr.clone(),
                    }));
                };
                let (list_shape, base_patch) =
                    decode_budgeted_patch(&pp, &p_addr, p_raw, schemas, assets, budget)
                        .map_err(invalid)?;
                let child_val = sp
                    .decode_budgeted(raw, schemas, assets, budget)
                    .map_err(invalid)?;
                if let Some(delta) =
                    build_single_key_patch(&list_shape, item_key.clone(), field_tail, child_val)
                {
                    let composed =
                        compose_keyed_list_patches(&base_patch, &delta, &list_shape, None, None)
                            .map_err(|err| {
                                invalid(PrefabOverrideError::KeyedListPatch(
                                    p_addr.clone(),
                                    Box::new(err),
                                ))
                            })?;
                    let encoded = encode_keyed_list_patch(&pp, &p_addr, &composed, schemas, assets)
                        .map_err(invalid)?;
                    mount.keyed_list_patches.insert(p_addr, encoded);
                    continue;
                }
            }

            // Check if an existing base-mount override is a strict ancestor of `sub_addr`.
            let ancestor_ov = mount.overrides.iter().find_map(|(ov_addr, ov_raw)| {
                let op = PrefabOverridePath::parse(ov_addr, schemas).ok()?;
                if op.child_path() == sp.child_path() && op.component() == sp.component() {
                    let rest = sp.field().segments().strip_prefix(op.field().segments())?;
                    if !rest.is_empty() {
                        return Some((ov_addr.clone(), op, ov_raw, rest.to_vec()));
                    }
                }
                None
            });
            if let Some((ov_addr, op, ov_raw, rest)) = ancestor_ov {
                let mut parent_val = op
                    .decode_budgeted(ov_raw, schemas, assets, budget)
                    .map_err(invalid)?;
                let child_val = sp
                    .decode_budgeted(raw, schemas, assets, budget)
                    .map_err(invalid)?;
                let rest_path = ComponentFieldPath::new(rest);
                if let Ok(Some(parent_shape)) = op.value_shape(schemas) {
                    let resolved = parent_val
                        .resolve_set_path_with_shape(&rest_path, &parent_shape)
                        .map_err(|e| invalid(e.into()))?;
                    parent_val
                        .set_path(&resolved, child_val)
                        .map_err(|e| invalid(e.into()))?;
                } else {
                    parent_val
                        .set_path(&rest_path, child_val)
                        .map_err(|e| invalid(e.into()))?;
                }
                let encoded =
                    encode_override_value(&op, &parent_val, schemas, assets).map_err(invalid)?;
                mount.overrides.insert(ov_addr, encoded);
                continue;
            }
        }

        // Remove any prefix-overlapping base overrides and keyed_list_patches before inserting.
        let rm_patches: Vec<String> = mount
            .keyed_list_patches
            .keys()
            .filter(|addr| {
                *addr == sub_addr
                    || sub_path.as_ref().is_some_and(|sp| {
                        PrefabOverridePath::parse(addr, schemas)
                            .ok()
                            .is_some_and(|pp| same_target_and_overlap(sp, &pp))
                    })
            })
            .cloned()
            .collect();
        for k in rm_patches {
            mount.keyed_list_patches.remove(&k);
            mount.override_baselines.remove(&k);
        }
        let rm_overrides: Vec<String> = mount
            .overrides
            .keys()
            .filter(|addr| {
                *addr == sub_addr
                    || sub_path.as_ref().is_some_and(|sp| {
                        PrefabOverridePath::parse(addr, schemas)
                            .ok()
                            .is_some_and(|op| same_target_and_overlap(sp, &op))
                    })
            })
            .cloned()
            .collect();
        for k in rm_overrides {
            mount.overrides.remove(&k);
            mount.override_baselines.remove(&k);
        }
        mount.overrides.insert(sub_addr.clone(), raw.clone());
    }

    // 2. Materialize keyed_list_patches, composing with existing base mount patches and folding
    //    overlapping base mount overrides cleanly instead of overwriting or leaving conflicts.
    for (sub_addr, raw_patch) in keyed_list_patches {
        let invalid = |err| PrefabVariantError::field(sub_addr, err);
        let sub_path = PrefabOverridePath::parse(sub_addr, schemas).ok();

        if let Some(ref sp) = sub_path {
            let (list_shape, variant_patch) =
                decode_budgeted_patch(sp, sub_addr, raw_patch, schemas, assets, budget)
                    .map_err(invalid)?;

            // Check if base mount already owns a whole-list or ancestor override covering `sp`.
            let covering_ov = mount.overrides.iter().find_map(|(ov_addr, ov_raw)| {
                let op = PrefabOverridePath::parse(ov_addr, schemas).ok()?;
                if op.child_path() == sp.child_path() && op.component() == sp.component() {
                    let rest = sp.field().segments().strip_prefix(op.field().segments())?;
                    return Some((ov_addr.clone(), op, ov_raw, rest.to_vec()));
                }
                None
            });
            if let Some((ov_addr, op, ov_raw, rest)) = covering_ov {
                let mut parent_val = op
                    .decode_budgeted(ov_raw, schemas, assets, budget)
                    .map_err(invalid)?;
                if rest.is_empty() {
                    let patched = variant_patch
                        .validate_and_apply(&parent_val, &list_shape)
                        .map_err(|err| {
                            invalid(PrefabOverrideError::KeyedListPatch(
                                sub_addr.clone(),
                                Box::new(err),
                            ))
                        })?;
                    let encoded =
                        encode_override_value(&op, &patched, schemas, assets).map_err(invalid)?;
                    mount.overrides.insert(ov_addr, encoded);
                } else {
                    let rest_path = ComponentFieldPath::new(rest);
                    let resolved = if let Ok(Some(parent_shape)) = op.value_shape(schemas) {
                        parent_val
                            .resolve_path_with_shape(&rest_path, &parent_shape)
                            .map_err(|e| invalid(e.into()))?
                    } else {
                        rest_path
                    };
                    let current_list = parent_val
                        .read_path(&resolved)
                        .map_err(|e| invalid(e.into()))?;
                    let patched = variant_patch
                        .validate_and_apply(&current_list, &list_shape)
                        .map_err(|err| {
                            invalid(PrefabOverrideError::KeyedListPatch(
                                sub_addr.clone(),
                                Box::new(err),
                            ))
                        })?;
                    parent_val
                        .set_path(&resolved, patched)
                        .map_err(|e| invalid(e.into()))?;
                    let encoded = encode_override_value(&op, &parent_val, schemas, assets)
                        .map_err(invalid)?;
                    mount.overrides.insert(ov_addr, encoded);
                }
                continue;
            }

            // Replay inherited descendant patches in the mounted namespace. Feed their
            // results into the same keyed field composer as ordinary child overrides.
            let overlaps: Vec<_> = mount
                .keyed_list_patches
                .keys()
                .filter_map(|addr| {
                    let pp = PrefabOverridePath::parse(addr, schemas).ok()?;
                    (pp != *sp && same_target_and_overlap(sp, &pp)).then(|| (addr.clone(), pp))
                })
                .collect();
            for (addr, pp) in overlaps {
                let conflict = || {
                    invalid(PrefabOverrideError::OverlappingKeyedListPatch {
                        patch: sub_addr.clone(),
                        override_address: addr.clone(),
                    })
                };
                let Some([ComponentFieldPathSegment::Key(_), ..]) =
                    pp.field().segments().strip_prefix(sp.field().segments())
                else {
                    return Err(conflict());
                };
                let base = mounted_value(mount.asset, &pp)?.ok_or_else(conflict)?;
                let (shape, patch) = decode_budgeted_patch(
                    &pp,
                    &addr,
                    &mount.keyed_list_patches[&addr],
                    schemas,
                    assets,
                    budget,
                )
                .map_err(invalid)?;
                let result = patch.validate_and_apply(&base, &shape).map_err(|e| {
                    invalid(PrefabOverrideError::KeyedListPatch(
                        addr.clone(),
                        Box::new(e),
                    ))
                })?;
                let raw = encode_override_value(&pp, &result, schemas, assets).map_err(invalid)?;
                mount.keyed_list_patches.remove(&addr);
                mount.overrides.insert(addr, raw);
            }

            // Absorb any strict child overrides under `sp` from `mount.overrides` into a seed patch.
            let mut seed_patch = KeyedListPatch::default();
            let child_ovs: Vec<(String, PrefabOverridePath, Vec<ComponentFieldPathSegment>)> =
                mount
                    .overrides
                    .keys()
                    .filter_map(|ov_addr| {
                        let op = PrefabOverridePath::parse(ov_addr, schemas).ok()?;
                        if op.child_path() == sp.child_path() && op.component() == sp.component() {
                            let rest = op
                                .field()
                                .segments()
                                .strip_prefix(sp.field().segments())?
                                .to_vec();
                            if !rest.is_empty() {
                                return Some((ov_addr.clone(), op, rest));
                            }
                        }
                        None
                    })
                    .collect();
            for (ov_addr, op, rest) in child_ovs {
                let ov_raw = &mount
                    .overrides
                    .remove(&ov_addr)
                    .expect("collected override");
                mount.override_baselines.remove(&ov_addr);
                if let Some((ComponentFieldPathSegment::Key(item_key), field_tail)) =
                    rest.split_first()
                {
                    let val = op
                        .decode_budgeted(ov_raw, schemas, assets, budget)
                        .map_err(invalid)?;
                    let delta =
                        build_single_key_patch(&list_shape, item_key.clone(), field_tail, val)
                            .ok_or_else(|| invalid(PrefabOverrideError::InvalidPath))?;
                    seed_patch =
                        compose_keyed_list_patches(&seed_patch, &delta, &list_shape, None, None)
                            .map_err(|err| {
                                invalid(PrefabOverrideError::KeyedListPatch(
                                    sub_addr.clone(),
                                    Box::new(err),
                                ))
                            })?;
                } else {
                    // A standalone chain has no mounted list from which to resolve an index.
                    return Err(invalid(PrefabOverrideError::OverlappingKeyedListPatch {
                        patch: sub_addr.clone(),
                        override_address: ov_addr,
                    }));
                }
            }

            // Check if base mount already has a keyed_list_patch at the same address/path.
            let existing_same = mount.keyed_list_patches.keys().find_map(|p_addr| {
                let pp = PrefabOverridePath::parse(p_addr, schemas).ok()?;
                (pp == *sp).then(|| p_addr.clone())
            });
            let mut base_patch = if let Some(existing_addr) = existing_same {
                let existing_raw = mount
                    .keyed_list_patches
                    .remove(&existing_addr)
                    .expect("collected patch");
                decode_budgeted_patch(sp, &existing_addr, &existing_raw, schemas, assets, budget)
                    .map_err(invalid)?
                    .1
            } else {
                KeyedListPatch::default()
            };

            if !seed_patch.is_empty() {
                base_patch =
                    compose_keyed_list_patches(&base_patch, &seed_patch, &list_shape, None, None)
                        .map_err(|err| {
                        invalid(PrefabOverrideError::KeyedListPatch(
                            sub_addr.clone(),
                            Box::new(err),
                        ))
                    })?;
            }
            let composed = if base_patch.is_empty() {
                variant_patch
            } else {
                compose_keyed_list_patches(&base_patch, &variant_patch, &list_shape, None, None)
                    .map_err(|err| {
                        invalid(PrefabOverrideError::KeyedListPatch(
                            sub_addr.clone(),
                            Box::new(err),
                        ))
                    })?
            };
            if composed.is_empty() {
                mount.keyed_list_patches.remove(sub_addr);
                mount.override_baselines.remove(sub_addr);
            } else {
                let encoded = encode_keyed_list_patch(sp, sub_addr, &composed, schemas, assets)
                    .map_err(invalid)?;
                mount.keyed_list_patches.insert(sub_addr.clone(), encoded);
            }
        } else {
            mount.overrides.remove(sub_addr);
            mount
                .keyed_list_patches
                .insert(sub_addr.clone(), raw_patch.clone());
        }
    }
    for key in mount
        .overrides
        .keys()
        .chain(mount.keyed_list_patches.keys())
    {
        if let Ok(path) = PrefabOverridePath::parse(key, schemas)
            && let Some(baseline) = baselines.remove(&path)
        {
            mount.override_baselines.insert(key.clone(), baseline);
        }
    }
    mount.override_baselines.retain(|key, _| {
        mount.overrides.contains_key(key) || mount.keyed_list_patches.contains_key(key)
    });
    Ok(())
}
