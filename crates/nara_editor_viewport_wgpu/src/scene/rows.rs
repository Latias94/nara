use super::*;
use nara_render_2d::tilemap::{TileCell, TileIndex, TileLayer};

impl SceneRow {
    pub(super) fn read(entity: &SceneEntity) -> Result<Self, PreviewError> {
        let visibility = typed::<Visibility>(entity)?.unwrap_or_default();
        let transform = typed::<Transform>(entity)?;
        let suggests_3d_view = is_3d(entity);
        let sprite = typed::<SpriteSource>(entity)?;
        let map = typed::<TilemapSource>(entity)?;
        let planar_draw = sprite.is_some()
            || map.is_some()
            || entity.components.keys().any(|id| {
                matches!(
                    id.as_str(),
                    "nara.Mesh2dSource" | "nara.Text2d" | "nara.MultiMesh2d"
                )
            });
        let render_layers = typed(entity)?;
        let camera = typed::<CameraSource>(entity)?;
        let directional = typed(entity)?;
        let spot = typed(entity)?;
        let point = typed(entity)?;
        Ok(Self {
            id: entity.id,
            name: entity.name.clone(),
            parent: entity.parent,
            model: typed(entity)?,
            sprite_3d: typed(entity)?,
            sprite_animator: typed(entity)?,
            mesh_3d: typed(entity)?,
            material_3d: typed(entity)?,
            camera_owned: camera.is_some(),
            gtao: typed(entity)?,
            camera_3d: camera
                .filter(|c| c.pipeline == CameraKind::Pbr3d)
                .map(|source| {
                    Camera::from_source(&source, render_layers)
                        .map_err(|_| PreviewError::InvalidCamera)
                })
                .transpose()?,
            directional,
            point,
            spot,
            ambient: typed(entity)?,
            sky: typed(entity)?,
            gradient: typed(entity)?,
            not_shadow_caster: typed(entity)?,
            not_shadow_receiver: typed(entity)?,
            render_layers,
            render_order_2d: typed(entity)?,
            origin_exempt: typed(entity)?,
            proxy: None,
            bounds: (suggests_3d_view || (transform.is_some() && !planar_draw))
                .then(|| SpatialMarker::read(entity, suggests_3d_view, directional, spot, point))
                .transpose()?,
            transform,
            authored_visibility: visibility,
            visibility,
            map,
            orientations: typed(entity)?,
            tileset: None,
            sprite,
            collider: match typed::<ColliderSource>(entity) {
                Ok(collider) => collider,
                Err(_) if collider_draft::<ColliderSource>(entity).is_some() => None,
                Err(error) => return Err(error),
            },
            geometry: typed(entity)?,
            clip_mask: typed(entity)?,
            canvas_group: typed(entity)?,
            lighting_2d: Lighting2dRow::read(entity)?,
        })
    }

    pub(super) fn preview_transform(&self) -> Option<Transform> {
        self.transform.or_else(|| {
            (self.sprite_3d.is_some()
                || self.model.is_some()
                || self.camera_3d.is_some()
                || self.lighting_2d.camera.is_some()
                || self.collider.is_some())
            .then_some(Transform::IDENTITY)
        })
    }

    pub(super) fn renderer_sprite(
        &self,
        images: &HashMap<AssetId, PreviewImage>,
        server: Option<&AssetServer>,
    ) -> Option<Sprite> {
        let source = self.sprite.as_ref()?;
        let resolve_image = |key: AssetProductRef| {
            if key.is_primary() {
                images.get(&key.source_id()).map(|image| image.handle)
            } else {
                server.and_then(|server| server.get_product_handle::<ImageAsset>(key))
            }
        };
        let image = source.image.and_then(resolve_image);
        let normal_map = source.normal_map.and_then(resolve_image);
        let scale_mode = source.slice.map_or(SpriteScaleMode::Stretch, |slice| {
            SpriteScaleMode::Sliced(NineSlice::new(slice.x, slice.y, slice.z, slice.w))
        });
        let alpha_mode = if source.additive {
            AlphaMode::Blend(BlendMode::Additive)
        } else {
            AlphaMode::Blend(BlendMode::Straight)
        };
        let mut sprite = image
            .map_or_else(
                || Sprite::from_color(source.size, source.tint()),
                |image| Sprite::from_image(image, source.size).with_tint(source.tint()),
            )
            .with_layer(source.layer)
            .with_flip(source.flip_x, source.flip_y)
            .with_scale_mode(scale_mode)
            .with_alpha_mode(alpha_mode)
            .with_normal_scale(source.normal_scale);
        sprite.apply_source_layout(source);
        if let Some(normal_map) = normal_map {
            sprite = sprite.with_normal_map(normal_map);
        }
        Some(sprite)
    }
}

pub(super) fn apply_rows(
    world: &mut World,
    entities: &mut HashMap<EntityUuid, Entity>,
    rows: Vec<SceneRow>,
    images: &HashMap<AssetId, PreviewImage>,
    materials: &HashMap<AssetId, ShaderMaterial2d>,
    removed: &[EntityUuid],
    shaded: &mut ShadedScene,
) {
    for row in &rows {
        entities.entry(row.id).or_insert_with(|| {
            world
                .spawn((
                    PreviewEntity {
                        id: row.id,
                        authored_visibility: row.authored_visibility,
                    },
                    GlobalTransform::IDENTITY,
                    row.visibility,
                ))
                .id()
        });
    }

    for row in &rows {
        let mut entity = world.entity_mut(entities[&row.id]);
        let parent = row.parent.and_then(|id| entities.get(&id).copied());
        if entity.get::<ChildOf>().map(ChildOf::parent) != parent {
            entity.remove::<ChildOf>();
        }
    }
    for id in removed {
        shaded.remove(id);
        if let Some(entity) = entities.remove(id)
            && let Ok(entity) = world.get_entity_mut(entity)
        {
            entity.despawn();
        }
    }
    for mut row in rows {
        let id = entities[&row.id];
        shaded.apply(world, id, &mut row, images);
        let sprite = row.renderer_sprite(images, world.get_resource::<AssetServer>());
        let transform = row.preview_transform();
        let mut entity = world.entity_mut(id);
        set_optional(&mut entity, row.render_order_2d);
        set_optional(&mut entity, row.origin_exempt);
        if entity
            .get::<PreviewEntity>()
            .is_some_and(|preview| preview.authored_visibility != row.authored_visibility)
        {
            entity.insert(PreviewEntity {
                id: row.id,
                authored_visibility: row.authored_visibility,
            });
        }
        if entity.get::<Visibility>() != Some(&row.visibility) {
            entity.insert(row.visibility);
        }
        set_optional(&mut entity, sprite);
        let material = row.sprite.as_ref().and_then(|sprite| sprite.material);
        set_optional(
            &mut entity,
            material.and_then(|id| materials.get(&id)).cloned(),
        );
        set_optional(&mut entity, row.collider);
        set_optional(&mut entity, row.geometry);
        set_optional(&mut entity, row.clip_mask);
        set_optional(&mut entity, row.canvas_group);
        if let (Some(source), Some((handle, definitions))) = (&row.map, row.tileset) {
            sync_tiles(
                &mut entity,
                source,
                row.orientations.as_ref(),
                handle,
                &definitions,
            );
            let reuse_cells = entity.contains::<CachedTileCells>()
                && entity
                    .get::<TilemapSource>()
                    .is_some_and(|prev| prev.cells == source.cells);
            if !reuse_cells {
                entity.insert(CachedTileCells(Arc::from(source.cells.0.as_slice())));
            }
        } else {
            entity.remove::<Tilemap>();
            entity.remove::<CachedTileCells>();
        }
        set_optional(&mut entity, row.map);
        row.lighting_2d.apply(&mut entity);
        sync_preview_transform(&mut entity, transform);
        if entity.get::<ChildOf>().is_none()
            && let Some(parent) = row.parent.and_then(|id| entities.get(&id).copied())
        {
            entity.insert(ChildOf(parent));
        }
    }
}

fn sync_tiles(
    entity: &mut EntityWorldMut<'_>,
    source: &TilemapSource,
    orientations: Option<&nara_scene::components::TileOrientations>,
    handle: Handle<TileSet>,
    definitions: &[TileDefinition],
) {
    if !entity.contains::<Tilemap>() {
        entity.insert(Tilemap::new(source.tile_size).with_tileset(handle));
    }
    let mut map = entity.get_mut::<Tilemap>().expect("inserted preview map");
    {
        map.tile_size = source.tile_size;
        map.tileset = Some(handle);
        let stale = map
            .cells()
            .filter_map(|(coord, _)| {
                let x = i64::from(coord.x) - i64::from(source.origin_x);
                let y = i64::from(coord.y) - i64::from(source.origin_y);
                (!(0..i64::from(source.width)).contains(&x)
                    || !(0..i64::from(source.height)).contains(&y))
                .then_some(coord)
            })
            .collect::<Vec<_>>();
        for coord in stale {
            map.remove_cell(coord);
        }
    }
    map.layer = TileLayer::new(source.layer);
    map.set_tile_definitions(definitions);
    let grid = source.grid(orientations);
    for (index, &value) in grid.ids().iter().enumerate() {
        let Some((x, y)) = source.cell_coordinates(index) else {
            continue;
        };
        let coord = TileCoord::new(x, y);
        let cell = value.checked_sub(1).map(|tile| {
            TileCell::from_authored(TileIndex::new(u32::from(tile)), grid.orientation(index))
        });
        if map.get_cell(coord) != cell.as_ref() {
            if let Some(cell) = cell {
                map.set_cell(coord, cell);
            } else {
                map.remove_cell(coord);
            }
        }
    }
}

pub(super) fn sync_preview_transform(entity: &mut EntityWorldMut<'_>, value: Option<Transform>) {
    let value = value.or_else(|| {
        let world = entity.world();
        let transform_id = world.component_id::<Transform>()?;
        entity
            .archetype()
            .components()
            .iter()
            .any(|&id| {
                world
                    .get_required_components_by_id(id)
                    .is_some_and(|required| required.iter_ids().any(|id| id == transform_id))
            })
            .then_some(Transform::IDENTITY)
    });
    set_optional(entity, value);
}

pub(super) fn set_optional<T: Component + PartialEq>(
    entity: &mut EntityWorldMut<'_>,
    value: Option<T>,
) {
    if entity.get::<T>() != value.as_ref() {
        if let Some(value) = value {
            entity.insert(value);
        } else {
            entity.remove::<T>();
        }
    }
}
