use super::*;

#[test]
fn sampler_and_alpha_changes_keep_geometry_but_hidden_stale_maps_are_evicted() {
    let entity = Entity::PLACEHOLDER;
    let image = nara_asset::allocate_anonymous_handle::<nara_asset::image::ImageAsset>().unwrap();
    let layout = TileAtlasLayout::grid(Vec2::ONE, 1, 1);
    let tileset = TileSet::from_image(image, layout);
    let mut map = Tilemap::new(Vec2::ONE);
    let coord = TileCoord::new(0, 0);
    map.set_cell(coord, crate::tilemap::TileCell::new(TileIndex::new(0)));
    let mut cache = TileChunkCache::default();
    let geometry = cache.capture(entity, &map, Affine2::IDENTITY, Some(&tileset), false);
    let updated = tileset
        .with_sampler(crate::material::SamplerDescriptor::LINEAR_CLAMP)
        .with_alpha_mode(crate::material::AlphaMode::Blend(
            nara_asset::BlendMode::Additive,
        ));
    let same = cache.capture(entity, &map, Affine2::IDENTITY, Some(&updated), false);
    assert!(Arc::ptr_eq(&geometry, &same));

    let retain = |cache: &mut TileChunkCache, map: &Tilemap| {
        cache.retain(|_, instance, revision| {
            Arc::ptr_eq(instance, map.instance()) && revision == map.cell_revision()
        })
    };
    retain(&mut cache, &map);
    assert_eq!(cache.maps.len(), 1);
    map.remove_cell(coord);
    retain(&mut cache, &map);
    assert!(cache.maps.is_empty());
    map.set_cell(coord, crate::tilemap::TileCell::new(TileIndex::new(0)));
    cache.capture(entity, &map, Affine2::IDENTITY, Some(&updated), false);
    retain(&mut cache, &map.clone());
    assert!(cache.maps.is_empty());
}

#[test]
fn normal_map_presence_updates_a_resident_tile_basis() {
    let mut map = Tilemap::new(Vec2::ONE);
    let coord = TileCoord::new(0, 0);
    map.set_cell(
        coord,
        crate::tilemap::TileCell::new(TileIndex::new(0))
            .with_flip(true, false)
            .with_rotation(TileRotation::Ccw90),
    );
    let mut cache = TileChunkCache::default();
    let mut capture = |has_normal_map| {
        cache.capture(
            Entity::PLACEHOLDER,
            &map,
            Affine2::IDENTITY,
            None,
            has_normal_map,
        )
    };
    let normal = |chunks: &TilemapChunks| chunks.entries[&coord.chunk()].data.geometry[0].normal;
    let without_map = capture(false);
    let with_map = capture(true);
    assert_eq!(normal(&without_map), SpriteInstance::DEFAULT_NORMAL);
    assert_eq!(normal(&with_map), [0.0, -1.0, -1.0, 1.0]);
    assert!(Arc::ptr_eq(&with_map, &capture(true)));
    assert_eq!(normal(&capture(false)), SpriteInstance::DEFAULT_NORMAL);
}

#[test]
#[cfg(panic = "unwind")]
fn recovery_between_visual_sync_and_capture_rejects_cached_and_cold_geometry() {
    let wall = crate::tilemap::TileCell::new(TileIndex(0));
    let coord = TileCoord::new(0, 0);
    let map = Tilemap::new(Vec2::ONE).with_cell(coord, wall);
    let mut cache = TileChunkCache::default();
    let capture = |cache: &mut TileChunkCache| {
        cache.capture(Entity::PLACEHOLDER, &map, Affine2::IDENTITY, None, false)
    };
    let original = capture(&mut cache);
    assert_eq!(original.cell_count, 1);
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = map.mutation_log().snapshot();
            panic!("interrupted after visual sync");
        }))
        .is_err()
    );
    assert!(capture(&mut cache).entries.is_empty());
    assert!(cache.maps.is_empty());
    assert!(capture(&mut TileChunkCache::default()).entries.is_empty());
}

#[test]
fn breaking_a_wall_preserves_distant_geometry_and_opens_the_shadow_contour() {
    use crate::lighting::{PointLight2d, TilemapOccluder2d, capture_lighting_2d};
    use crate::tilemap::{TileCell, TileDefinition, TileRect};
    use nara_ecs::World;
    use nara_scene::spatial::InheritedVisibility;
    let mut world = World::new();
    let mut map = Tilemap::new(Vec2::ONE);
    map.set_tile_definitions(&[
        TileDefinition {
            solid: true,
            ..Default::default()
        },
        TileDefinition::default(),
    ]);
    map.edit_cells((0..64).flat_map(|x| {
        (0..64).map(move |y| {
            let tile = TileIndex(u32::from(x != 32));
            (TileCoord::new(x, y), Some(TileCell::new(tile)))
        })
    }));
    let id = world
        .spawn((
            map,
            TilemapOccluder2d::default(),
            InheritedVisibility::VISIBLE,
        ))
        .id();
    world.spawn((
        PointLight2d {
            radius: 128.,
            ..Default::default()
        },
        InheritedVisibility::VISIBLE,
    ));
    let mut cache = TileChunkCache::default();
    let capture = |cache: &mut TileChunkCache, map: &Tilemap| {
        cache.capture(Entity::PLACEHOLDER, map, Affine2::IDENTITY, None, false)
    };
    let blocked = |world: &World| {
        capture_lighting_2d(world)
            .unwrap()
            .occluders()
            .iter()
            .any(|rect| rect.min.y < 32.5 && rect.max.y > 32.5)
    };
    let before = capture(&mut cache, world.get::<Tilemap>(id).unwrap());
    assert!(blocked(&world));
    let mut map = world.get_mut::<Tilemap>(id).unwrap();
    map.clear_dirty_chunks();
    let initial = map.edit_revision();
    map.remove_cell(TileCoord::new(32, 32));
    assert_eq!(map.edit_revision(), initial + 1);
    let map = world.get::<Tilemap>(id).unwrap();
    let after = capture(&mut cache, map);
    assert!(!blocked(&world));
    let far = TileChunkCoord::new(1, 0);
    assert!(Arc::ptr_eq(
        &before.entries[&far].data,
        &after.entries[&far].data
    ));
    assert_eq!(after.cell_count, 4095);
    let r = map.sync_revisions();
    assert_eq!(
        (r.render_rev, r.lighting_rev),
        (r.edit_revision, r.edit_revision)
    );
    for report in [r.render, r.lighting] {
        assert_eq!(report.last_dirty_bounds, Some(TileRect::cell(32, 32)));
        assert!(report.last_scanned_cells < 64 * 64);
    }
    assert_eq!(r.render.last_scanned_cells, 1023);
    assert_eq!(r.lighting.last_scanned_cells, 31);
}

#[test]
fn dual_grid_quad_offsets_and_orientation_rebuild_without_simulation_edits() {
    use crate::tilemap::{
        TileAutoLayerDef, TileAutotileRule, TileCell, TileDefinition, TileRuleCandidate,
        TileSetAsset, TileTerrain, TileTerrainId, TileTransform, TilemapConsumer,
    };
    use nara_scene::spatial::GlobalTransform;
    let size = Vec2::new(10., 6.);
    let atlas = TileAtlasLayout::grid(size, 2, 1);
    let layer = |id, topology, z_order_offset| TileAutoLayerDef {
        id,
        name: format!("layer{id}"),
        topology,
        z_order_offset,
    };
    let rule = |layer, tile| TileAutotileRule {
        layer,
        terrain: TileTerrainId(0),
        chance: 10_000,
        symmetry: Default::default(),
        priority: 0,
        neighbors: Default::default(),
        extra_neighbors: Vec::new(),
        dual_corners: None,
        candidates: vec![TileRuleCandidate {
            tile: TileIndex(tile),
            weight: 1,
            transform: TileTransform::IDENTITY,
        }],
    };
    let mut asset = TileSetAsset {
        image: "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
        maps: Default::default(),
        sampler: Default::default(),
        layout: atlas.clone(),
        tiles: vec![TileDefinition::default(); 2],
        animations: vec![],
        terrains: vec![TileTerrain {
            name: "rock".into(),
            group_mask: Default::default(),
            default_tile: TileIndex(0),
            collision: TileDefinition {
                solid: true,
                ..Default::default()
            },
        }],
        auto_layers: vec![
            layer(3, TileGridTopology::Standard, 1),
            layer(7, TileGridTopology::DualGrid, -1),
        ],
        rules: vec![rule(7, 0), rule(3, 1)],
    };
    let image = nara_asset::allocate_anonymous_handle::<nara_asset::image::ImageAsset>().unwrap();
    let tileset = TileSet::from_image(image, atlas);
    let mut map = Tilemap::new(size);
    let target = TileCoord::new(0, 0);
    let far = TileCoord::new(96, 96);
    map.set_cell(far, TileCell::new(TileIndex(1)));
    map.set_terrain(target, Some(TileTerrainId(0)), &asset)
        .unwrap();
    let mut cache = TileChunkCache::default();
    let mut capture = |map: &Tilemap| {
        cache.capture(
            Entity::PLACEHOLDER,
            map,
            Affine2::IDENTITY,
            Some(&tileset),
            false,
        )
    };
    let before = capture(&map);
    assert_eq!(before.cell_count, 6);
    let chunk = &before.entries[&target.chunk()];
    assert_eq!(chunk.data.geometry[0].center, size);
    assert_eq!(chunk.data.geometry[1].center, size * 0.5);
    assert_eq!(chunk.column_starts[&0][0], 3);
    assert_eq!(chunk.column_starts[&2][0], 5);
    assert_eq!(
        before.entries[&TileChunkCoord::new(-1, -1)].data.geometry[0].center,
        Vec2::ZERO
    );
    assert_eq!(
        map.world_to_tile(Vec2::ZERO, &GlobalTransform::IDENTITY),
        Some(target)
    );
    assert_eq!(
        map.world_to_tile(Vec2::splat(-0.01), &GlobalTransform::IDENTITY),
        Some(TileCoord::new(-1, -1))
    );
    for consumer in [
        TilemapConsumer::Nav,
        TilemapConsumer::Lighting,
        TilemapConsumer::Physics,
    ] {
        map.mutation_log().snapshot().commit(consumer, 1);
    }
    let revision = map.edit_revision();
    map.clear_dirty_chunks();
    asset.rules[0].candidates[0].transform.rotation = TileRotation::Ccw90;
    map.refresh_terrain_tiles(&asset, 0).unwrap();
    assert_eq!(map.dirty_chunks().count(), 4);
    let after = capture(&map);
    let rotated = &after.entries[&target.chunk()].data;
    assert!(rotated.change.revision > chunk.data.change.revision);
    assert!(!Arc::ptr_eq(&chunk.data.geometry, &rotated.geometry));
    assert!(Arc::ptr_eq(
        &before.entries[&far.chunk()].data,
        &after.entries[&far.chunk()].data
    ));
    assert_eq!(rotated.geometry[0].x_axis, Vec2::new(0., 3.));
    assert_eq!(rotated.geometry[0].y_axis, Vec2::new(-5., 0.));
    asset.rules[0].candidates[0].transform.flip_h = true;
    map.refresh_terrain_tiles(&asset, 0).unwrap();
    let flipped = capture(&map);
    assert!(flipped.entries[&target.chunk()].data.geometry[0].uv.size.x < 0.);
    asset.auto_layers[1].topology = TileGridTopology::Standard;
    map.refresh_terrain_tiles(&asset, 0).unwrap();
    let standard = capture(&map);
    assert_eq!(standard.cell_count, 3);
    assert_eq!(
        standard.entries[&target.chunk()].data.geometry[0].center,
        size * 0.5
    );
    assert_eq!(map.edit_revision(), revision);
    for consumer in [
        TilemapConsumer::Nav,
        TilemapConsumer::Lighting,
        TilemapConsumer::Physics,
    ] {
        assert_eq!(map.mutation_log().snapshot().pending(consumer), None);
    }
}
