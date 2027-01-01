use super::*;
use nara_asset::allocate_anonymous_handle;
use nara_render_2d::tilemap::TileSetMapHandles;
use std::collections::hash_map::Entry;
use std::path::Path;

impl PreviewScene {
    // Editor projections normally sort by UUID, but validation accepts any entity order.
    pub(crate) fn find_scene_entity_index(
        entities: &[SceneEntity],
        id: EntityUuid,
    ) -> Option<usize> {
        entities
            .binary_search_by_key(&id, |entity| entity.id)
            .ok()
            .or_else(|| entities.iter().position(|entity| entity.id == id))
    }

    #[cfg(test)]
    pub(crate) fn set_document(
        &mut self,
        document: &SceneDocument,
        assets: Option<(&DirAssetSource, &ProjectAssetDatabase)>,
    ) -> Result<(), PreviewError> {
        let prepared = assets
            .map(|(source, database)| {
                PreviewAssets::load(document, source, database, &self.source_assets)
            })
            .transpose()?;
        self.install_document(document, prepared.as_ref())?;
        self.source_assets = prepared.unwrap_or_default();
        Ok(())
    }

    /// Returns true when the caller must install the incoming document.
    pub fn sync_hidden(
        &mut self,
        hidden: &std::collections::BTreeSet<EntityUuid>,
    ) -> Result<bool, PreviewError> {
        if self.hidden.is_empty() && hidden.is_empty() {
            return Ok(false);
        }
        // Stage the delta before writing. Tab switches can introduce IDs that are
        // not yet installed, or retire a previously hidden entity.
        let mut changes = Vec::new();
        for &id in self.hidden.symmetric_difference(hidden) {
            let Some(&entity) = self.entities.get(&id) else {
                self.hidden.clone_from(hidden);
                self.document = None;
                return Ok(true);
            };
            let visibility = if hidden.contains(&id) {
                Visibility::Hidden
            } else {
                self.world()
                    .get::<PreviewEntity>(entity)
                    .expect("installed entity")
                    .authored_visibility
            };
            changes.push((id, entity, visibility));
        }
        if changes.is_empty() {
            return Ok(false);
        }
        self.runtime.with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                for &(_, entity, visibility) in &changes {
                    if world.get::<Visibility>(entity) != Some(&visibility) {
                        world.entity_mut(entity).insert(visibility);
                    }
                }
            })
        })?;
        self.propagate_scene()?;
        for (id, _, _) in changes {
            if hidden.contains(&id) {
                self.hidden.insert(id);
            } else {
                self.hidden.remove(&id);
            }
        }
        Ok(false)
    }

    pub fn install_document(
        &mut self,
        document: &SceneDocument,
        assets: Option<&PreviewAssets>,
    ) -> Result<(), PreviewError> {
        self.full_rebuilds += 1;
        let root = assets.and_then(|assets| assets.root.as_deref());
        let same_root = self.asset_root.as_deref() == root;
        let same_document = self.document.as_ref() == Some(document);

        if !same_document {
            document.validate()?;
        }
        let mut rows = document
            .entities
            .iter()
            .map(SceneRow::read)
            .collect::<Result<Vec<_>, _>>()?;

        for row in &mut rows {
            if self.hidden.contains(&row.id) {
                row.visibility = Visibility::Hidden;
            }
        }
        let mut images = HashMap::new();
        let mut materials = HashMap::new();
        let mut pending = Vec::new();
        let mut tilesets = HashMap::new();
        if let Some(assets) = assets {
            let installed = self.runtime.world().resource::<Assets<ImageAsset>>();
            for row in &rows {
                let sprite = row.sprite.as_ref();
                let normal = sprite
                    .and_then(|sprite| sprite.normal_map)
                    .filter(|key| key.is_primary())
                    .map(|key| key.source_id());
                let sky = row
                    .sky
                    .and_then(|sky| sky.image)
                    .filter(|key| key.is_primary())
                    .map(|key| key.source_id())
                    .filter(|id| assets.images.contains_key(id));
                let tileset_images = row
                    .map
                    .as_ref()
                    .and_then(|map| assets.tilesets.get(&map.tileset))
                    .map(nara_asset::tilemap::TileSetAsset::image_dependencies)
                    .into_iter()
                    .flatten();
                for id in sprite
                    .and_then(|sprite| sprite.image)
                    .filter(|key| key.is_primary())
                    .map(|key| key.source_id())
                    .into_iter()
                    .chain(normal)
                    .chain(sky)
                    .chain(tileset_images)
                {
                    if let Entry::Vacant(entry) = images.entry(id) {
                        let Some(prepared) = assets.images.get(&id) else {
                            if assets.errors.contains_key(&AssetProductRef::primary(id)) {
                                continue;
                            }
                            return Err(PreviewError::UnpreparedAsset(id));
                        };
                        let handle = match self.images.get(&id).filter(|_| same_root) {
                            Some(cached) => cached.handle,
                            None => allocate_anonymous_handle()?,
                        };
                        let unchanged = installed.get(handle).is_some_and(|previous| {
                            previous.content_hash() == prepared.content_hash()
                        });
                        if !unchanged {
                            pending.push((handle, prepared.clone()));
                        }
                        let alpha_pixels = if unchanged {
                            self.images
                                .get(&id)
                                .filter(|_| same_root)
                                .and_then(|cached| cached.alpha_pixels.clone())
                                .or_else(|| rgba8_alpha_pixels(prepared))
                        } else {
                            rgba8_alpha_pixels(prepared)
                        };
                        entry.insert(PreviewImage {
                            handle,
                            alpha_pixels,
                        });
                    }
                }
                if let Some(id) = sprite.and_then(|sprite| sprite.material)
                    && let Entry::Vacant(entry) = materials.entry(id)
                {
                    let binding = assets
                        .material(id)
                        .ok_or(PreviewError::UnpreparedAsset(id))?;
                    entry.insert(binding.clone());
                }
            }
        }
        let mut invalid_tilemaps = BTreeSet::new();
        if let Some(assets) = assets {
            for row in &mut rows {
                let Some(map) = &row.map else { continue };
                let Some(source) = assets.tilesets.get(&map.tileset) else {
                    continue;
                };
                if assets.tilemap_errors.contains_key(&row.id)
                    || map
                        .validate()
                        .and_then(|()| map.validate_tile_indices(source.tiles.len()))
                        .is_err()
                {
                    invalid_tilemaps.insert(row.id);
                    continue;
                }
                if let Entry::Vacant(entry) = tilesets.entry(map.tileset) {
                    let Some(atlas_image) = images.get(&source.image) else {
                        continue;
                    };
                    let map_handles = TileSetMapHandles {
                        normal_map: source
                            .maps
                            .normal_map
                            .and_then(|id| images.get(&id))
                            .map(|image| image.handle),
                        specular_roughness_map: source
                            .maps
                            .specular_roughness_map
                            .and_then(|id| images.get(&id))
                            .map(|image| image.handle),
                        mask_map: source
                            .maps
                            .mask_map
                            .and_then(|id| images.get(&id))
                            .map(|image| image.handle),
                    };
                    let visual =
                        TileSet::from_asset_with_maps(atlas_image.handle, source, map_handles)
                            .map_err(|error| PreviewError::Tilemap(error.to_string()))?;
                    let previous = self.tilesets.get(&map.tileset);
                    let handle = match previous {
                        Some(previous) => previous.handle,
                        None => allocate_anonymous_handle()?,
                    };
                    let definitions = previous
                        .filter(|previous| *previous.definitions == source.tiles[..])
                        .map_or_else(
                            || Arc::from(source.tiles.as_slice()),
                            |previous| Arc::clone(&previous.definitions),
                        );
                    entry.insert(PreviewTileset {
                        handle,
                        visual,
                        definitions,
                    });
                }
                row.tileset = tilesets
                    .get(&map.tileset)
                    .map(|set| (set.handle, Arc::clone(&set.definitions)));
            }
        }
        let retired = self
            .images
            .iter()
            .filter_map(|(id, previous)| {
                images
                    .get(id)
                    .is_none_or(|image| image.handle != previous.handle)
                    .then_some(previous.handle)
            })
            .collect::<Vec<_>>();

        if !same_document
            || !pending.is_empty()
            || !retired.is_empty()
            || self.tilesets != tilesets
            || self.invalid_tilemaps != invalid_tilemaps
            || self.materials != materials
            || self.shaded.models_changed(assets)
        {
            self.shaded
                .prepare_rows(self.world(), &self.entities, assets, &mut rows)?;
            let mut batch = AssetBatch::default();
            for (id, set) in &tilesets {
                if self
                    .tilesets
                    .get(id)
                    .is_none_or(|old| old.visual != set.visual)
                {
                    batch.stage(set.handle, Some(set.visual.clone()));
                }
            }
            for (id, set) in &self.tilesets {
                if !tilesets.contains_key(id) {
                    batch.stage(set.handle, None);
                }
            }
            for (handle, value) in pending {
                batch.stage(handle, Some(value));
            }
            for handle in retired {
                batch.stage(handle, None);
            }
            let catalogue = self
                .shaded
                .stage_products(self.world(), assets, &mut batch)?;
            self.runtime
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        batch.commit(world)?;
                        if let Some(server) = catalogue {
                            world.insert_resource(server);
                            self.shaded.adopt_products(assets);
                        }
                        let live: HashSet<_> = rows.iter().map(|row| row.id).collect();
                        let removed: Vec<_> = self
                            .entities
                            .keys()
                            .copied()
                            .filter(|id| !live.contains(id))
                            .collect();
                        self.lighting_2d.sync_rows(&rows, &removed);
                        apply_rows(
                            world,
                            &mut self.entities,
                            rows,
                            &images,
                            &materials,
                            &removed,
                            &mut self.shaded,
                        );
                        Ok::<(), PreviewError>(())
                    })
                })?
                .output?;
            self.discard_missing_flipbook_preview();
            self.propagate_scene()?;
        }
        self.tilesets = tilesets;
        self.invalid_tilemaps = invalid_tilemaps;
        self.image_alpha_by_handle = images
            .values()
            .filter_map(|image| {
                image
                    .alpha_pixels
                    .as_ref()
                    .map(|alpha| (image.handle, alpha.clone()))
            })
            .collect();
        self.images = images;
        self.materials = materials;
        if !same_root {
            self.asset_root = root.map(Path::to_path_buf);
        }
        self.asset_errors = assets
            .map(|assets| {
                assets
                    .errors
                    .iter()
                    .map(|(&key, error)| (key, error.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        if !same_document {
            self.support_2d = Preview2dSupportReport::inspect_document(document);
            self.skipped_3d = Preview3dParityReport::skipped_components_for_document(document);
            self.document = Some(document.clone());
        }
        self.refresh_parity_3d();
        if !same_root || !same_document {
            self.ai_overlay = Default::default();
        }
        Ok(())
    }

    /// Only validated session deltas enter this path. A new asset binding needs the full
    /// staging pass so missing resources cannot partially publish a document.
    pub fn install_changes(
        &mut self,
        document: &SceneDocument,
        assets: &PreviewAssets,
        changes: &SceneChangeSet,
    ) -> Result<(), PreviewError> {
        if changes.structural_reset
            || self.asset_root != assets.root
            || self.shaded.models_changed(Some(assets))
        {
            self.install_document(document, Some(assets))?;
            if changes.structural_reset {
                self.clear_ai_overlay();
            }
            return Ok(());
        }
        let ready_unstaged_image = |key: AssetProductRef| {
            if key.is_primary() {
                let id = key.source_id();
                !self.images.contains_key(&id) && assets.images.contains_key(&id)
            } else {
                self.world()
                    .get_resource::<AssetServer>()
                    .and_then(|server| server.get_product_handle::<ImageAsset>(key))
                    .is_none()
                    && assets.surfaces.images.contains_key(&key)
            }
        };
        let missing_image = |key: AssetProductRef| {
            if key.is_primary() {
                let id = key.source_id();
                !self.images.contains_key(&id)
                    && (assets.images.contains_key(&id) || !assets.errors.contains_key(&key))
            } else {
                self.world()
                    .get_resource::<AssetServer>()
                    .and_then(|server| server.get_product_handle::<ImageAsset>(key))
                    .is_none()
                    && (assets.surfaces.images.contains_key(&key)
                        || !assets.errors.contains_key(&key))
            }
        };
        let mut rows = Vec::with_capacity(changes.added.len() + changes.updated.len());
        let mut tilemap_validity_updates = Vec::new();
        for id in changes.added.iter().chain(&changes.updated) {
            let Some(index) = Self::find_scene_entity_index(&document.entities, *id) else {
                return self.install_document(document, Some(assets));
            };
            let mut row = SceneRow::read(&document.entities[index])?;
            if self.hidden.contains(id) {
                row.visibility = Visibility::Hidden;
            }
            if let Some(map) = &row.map {
                if let Some(set) = self.tilesets.get(&map.tileset) {
                    let Some(source) = assets.tilesets.get(&map.tileset) else {
                        return self.install_document(document, Some(assets));
                    };
                    if *set.definitions != source.tiles[..] || set.visual.maps() != source.maps {
                        return self.install_document(document, Some(assets));
                    }
                    if assets.tilemap_errors.contains_key(&row.id)
                        || map
                            .validate()
                            .and_then(|()| map.validate_tile_indices(source.tiles.len()))
                            .is_err()
                    {
                        tilemap_validity_updates.push((row.id, true));
                    } else {
                        row.tileset = Some((set.handle, Arc::clone(&set.definitions)));
                        tilemap_validity_updates.push((row.id, false));
                    }
                } else if assets.tilesets.contains_key(&map.tileset)
                    || !assets.errors.contains_key(&map.tileset)
                {
                    return self.install_document(document, Some(assets));
                }
            } else {
                tilemap_validity_updates.push((row.id, false));
            }
            let sprite = row.sprite.as_ref();
            if row
                .sky
                .and_then(|sky| sky.image)
                .is_some_and(ready_unstaged_image)
                || sprite.and_then(|s| s.image).is_some_and(missing_image)
                || sprite.and_then(|s| s.normal_map).is_some_and(missing_image)
                || sprite
                    .and_then(|s| s.material)
                    .is_some_and(|id| !self.materials.contains_key(&id))
            {
                return self.install_document(document, Some(assets));
            }
            rows.push(row);
        }
        if !rows.is_empty() || !changes.removed.is_empty() {
            self.shaded
                .prepare_rows(self.world(), &self.entities, Some(assets), &mut rows)?;
            self.runtime.with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    self.lighting_2d.sync_rows(&rows, &changes.removed);
                    apply_rows(
                        world,
                        &mut self.entities,
                        rows,
                        &self.images,
                        &self.materials,
                        &changes.removed,
                        &mut self.shaded,
                    )
                })
            })?;
            for id in &changes.removed {
                self.invalid_tilemaps.remove(id);
            }
            for (id, invalid) in tilemap_validity_updates {
                if invalid {
                    self.invalid_tilemaps.insert(id);
                } else {
                    self.invalid_tilemaps.remove(&id);
                }
            }
            self.support_2d = Preview2dSupportReport::inspect_document(document);
            self.skipped_3d = Preview3dParityReport::skipped_components_for_document(document);
            self.asset_errors = assets
                .errors
                .iter()
                .map(|(&key, error)| (key, error.to_string()))
                .collect();
            self.document = None;
            self.discard_missing_flipbook_preview();
            self.propagate_scene()?;
        }
        Ok(())
    }
}
