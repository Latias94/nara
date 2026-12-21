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
