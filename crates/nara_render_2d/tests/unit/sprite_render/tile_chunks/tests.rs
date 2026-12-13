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
    let geometry = cache.capture(entity, &map, Affine2::IDENTITY, Some(&tileset));
    let updated = tileset
        .with_sampler(crate::material::SamplerDescriptor::LINEAR_CLAMP)
        .with_alpha_mode(crate::material::AlphaMode::Blend(
            nara_asset::BlendMode::Additive,
        ));
    let same = cache.capture(entity, &map, Affine2::IDENTITY, Some(&updated));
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
    cache.capture(entity, &map, Affine2::IDENTITY, Some(&updated));
    retain(&mut cache, &map.clone());
    assert!(cache.maps.is_empty());
}
