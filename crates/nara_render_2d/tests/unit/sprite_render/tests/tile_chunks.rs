use crate::{
    camera::{FlatViewSet, ParallaxLayer2d, PreparedFlatViews, parallax::world_placement},
    lighting::Unlit2d,
};

use super::*;
use nara_ecs::{Res, ResMut};

#[test]
fn chunk_geometry_is_invalidated_by_cell_instance_atlas_and_transform_changes() {
    let mut app = sprite_app();
    let image = nara_asset::allocate_anonymous_handle().unwrap();
    insert_loaded_image(&mut app, image);
    let tileset = nara_asset::allocate_anonymous_handle().unwrap();
    let mut tilesets = Assets::<TileSet>::default();
    tilesets.insert(
        tileset,
        TileSet::from_image(image, TileAtlasLayout::grid(Vec2::ONE, 4, 1)),
    );
    let world = app.world_mut().unwrap();
    world.insert_resource(tilesets);
    world.spawn(camera(16.0));
    let near = TileCoord::new(0, 0);
    let far = TileCoord::new(64, 0);
    let mut map = Tilemap::new(Vec2::ONE).with_tileset(tileset);
    for coord in [near, far] {
        map.set_cell(coord, TileCell::new(TileIndex::new(1)));
    }
    let entity = world.spawn(map).id();

    let capture = |app: &mut App| {
        app.update_with_delta(Duration::ZERO).unwrap();
        let extracted = app.world().resource::<ExtractedSprites>();
        Arc::clone(&extracted.tilemaps()[0].chunks)
    };
    let first = capture(&mut app);
    assert_eq!(app.world().resource::<QueuedSpriteItems>().len(), 1);
    let steady = capture(&mut app);
    assert!(Arc::ptr_eq(&first, &steady));
    assert_eq!(first.entries.len(), 2);

    let world = app.world_mut().unwrap();
    let mut map = world.get_mut::<Tilemap>(entity).unwrap();
    let red = Color::rgb(1.0, 0.0, 0.0);
    map.set_cell(near, TileCell::new(TileIndex::new(1)).with_color(red));
    map.clear_dirty_chunks();
    let changed = capture(&mut app);
    assert!(Arc::ptr_eq(
        &first.entries[&far.chunk()].data,
        &changed.entries[&far.chunk()].data
    ));
    assert!(!Arc::ptr_eq(
        &first.entries[&near.chunk()].data,
        &changed.entries[&near.chunk()].data
    ));
    assert_eq!(changed.entries[&near.chunk()].data.geometry[0].color, red);
    assert_eq!(
        first.entries[&near.chunk()].data.geometry[0].color,
        Color::WHITE
    );

    let mut replacement = Tilemap::new(Vec2::ONE).with_tileset(tileset);
    replacement.set_cell(near, TileCell::new(TileIndex::new(0)));
    replacement.set_cell(far, TileCell::new(TileIndex::new(1)));
    replacement.set_cell(near, TileCell::new(TileIndex::new(2)));
    app.world_mut()
        .unwrap()
        .entity_mut(entity)
        .insert(replacement);
    let replaced = capture(&mut app);
    let near_replacement = &replaced.entries[&near.chunk()].data;
    assert_eq!(
        near_replacement.change,
        changed.entries[&near.chunk()].data.change
    );
    assert_eq!(near_replacement.geometry[0].uv.min, Vec2::new(0.5, 0.0));
    assert_eq!(near_replacement.geometry[0].color, Color::WHITE);

    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<TileSet>>()
        .insert(
            tileset,
            TileSet::from_image(image, TileAtlasLayout::grid(Vec2::ONE, 2, 2)),
        );
    let reloaded = capture(&mut app);
    assert_eq!(
        reloaded.entries[&near.chunk()].data.geometry[0].uv.min,
        Vec2::new(0.0, 0.5)
    );
    assert_eq!(
        reloaded.entries[&far.chunk()].data.geometry[0].uv.size,
        Vec2::splat(0.5)
    );

    let world = app.world_mut().unwrap();
    world.get_mut::<Transform>(entity).unwrap().translation.x = -64.0;
    let moved = capture(&mut app);
    assert_eq!(
        moved.entries[&far.chunk()].data.geometry[0].center,
        Vec2::splat(0.5)
    );
    assert_eq!(
        app.world().resource::<QueuedSpriteItems>().as_slice()[0]
            .tile_chunk
            .as_ref()
            .unwrap()
            .change
            .coord,
        far.chunk()
    );
    let world = app.world_mut().unwrap();
    world.get_mut::<Tilemap>(entity).unwrap().remove_cell(far);
    let removed = capture(&mut app);
    assert_eq!(removed.entries.len(), 1);
    assert!(Arc::ptr_eq(
        &removed.entries[&near.chunk()].data,
        &moved.entries[&near.chunk()].data
    ));
    assert!(app.world().resource::<QueuedSpriteItems>().is_empty());
}

#[test]
fn chunks_preserve_authored_ties_and_sprite_interleaving_when_lighting_changes() {
    let mut app = sprite_app();
    let world = app.world_mut().unwrap();
    world.spawn(camera(100.0));
    let mut map = Tilemap::new(Vec2::ONE).with_y_sort_anchor(Vec2::ZERO);
    let coords = [
        TileCoord::new(0, 31),
        TileCoord::new(0, 32),
        TileCoord::new(1, 31),
        TileCoord::new(1, 32),
    ];
    for coord in coords.into_iter().rev() {
        map.set_cell(coord, TileCell::new(TileIndex::new(0)));
    }
    let map = world.spawn(map).id();
    let divider = world
        .spawn((
            Sprite::from_color(Vec2::ONE, Color::WHITE).with_y_sort_anchor(Vec2::ZERO),
            Transform::from_xy(0.0, 32.0),
            Unlit2d,
        ))
        .id();
    let tie = world
        .spawn((
            Sprite::from_color(Vec2::ONE, Color::WHITE).with_y_sort_anchor(Vec2::ZERO),
            Transform::from_xy(0.0, 32.5),
        ))
        .id();

    let draw = |app: &mut App, map_unlit: bool| {
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        let extracted = world.resource::<ExtractedSprites>();
        assert_eq!(
            extracted.as_slice()[..4]
                .iter()
                .map(|sprite| sprite.kind)
                .collect::<Vec<_>>(),
            coords.map(|coord| ExtractedSpriteKind::TilemapCell {
                coord,
                tile: TileIndex::new(0)
            })
        );
        let items = world.resource::<QueuedSpriteItems>().as_slice();
        assert_eq!(
            items
                .iter()
                .map(|item| (item.entity, item.source_order))
                .collect::<Vec<_>>(),
            [
                (map, 1),
                (map, 3),
                (tie, 5),
                (divider, 4),
                (map, 0),
                (map, 2)
            ]
        );
        let batches = world.resource::<SpriteBatches>().as_slice();
        assert_eq!(
            batches
                .iter()
                .map(|batch| (batch.kind, batch.unlit, batch.instances.len()))
                .collect::<Vec<_>>(),
            [
                (SpriteBatchKind::Tilemap, map_unlit, 2),
                (SpriteBatchKind::Sprite, false, 1),
                (SpriteBatchKind::Sprite, true, 1),
                (SpriteBatchKind::Tilemap, map_unlit, 2)
            ]
        );
        assert_eq!(
            batches
                .iter()
                .flat_map(|batch| batch.instances.iter().copied())
                .collect::<Vec<_>>(),
            items.iter().map(|item| item.instance).collect::<Vec<_>>()
        );
        Arc::clone(&extracted.tilemaps()[0].chunks)
    };
    let lit = draw(&mut app, false);
    app.world_mut().unwrap().entity_mut(map).insert(Unlit2d);
    let unlit = draw(&mut app, true);
    assert!(Arc::ptr_eq(&lit, &unlit));
}

#[test]
fn chunk_visibility_uses_parallax_in_the_snapped_affine_view() {
    let mut app = sprite_app();
    let pose = Transform::from_xy(0.49, -0.49)
        .with_rotation_z(0.4)
        .with_scale(Vec2::new(-1.25, 0.75).extend(1.0));
    let mut snapped = crate::projected_affine(&GlobalTransform::from(pose)).unwrap();
    snapped.translation = snapped.translation.round();
    app.add_systems(
        CoreStage::Extract,
        (move |views: Res<PreparedFlatViews>,
               mut overrides: ResMut<nara_render_data::CameraShotOverrides>| {
            let view = views.iter().next().unwrap();
            let shot = ViewMapping2d::orthographic(snapped.into(), 8.0, view.viewport).unwrap();
            overrides.insert(
                view.camera_entity,
                nara_render_data::ShotOverride::Flat(shot),
            );
        })
        .in_set(FlatViewSet::PrepareOverrides),
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    world.spawn((camera(8.0), pose));
    let parent = world
        .spawn(
            Transform::IDENTITY
                .with_rotation_z(-0.25)
                .with_scale(Vec2::new(1.5, -0.5).extend(1.0)),
        )
        .id();
    let near = TileCoord::new(0, 0);
    let far = TileCoord::new(128, 0);
    let mut map = Tilemap::new(Vec2::new(0.5, 0.25));
    for coord in [near, far] {
        map.set_cell(
            coord,
            TileCell::new(TileIndex::new(0)).with_rotation(crate::tilemap::TileRotation::Ccw90),
        );
    }
    let entity = world
        .spawn((
            map,
            ChildOf(parent),
            ParallaxLayer2d {
                offset: Vec2::ZERO,
                factor: Vec2::ONE,
            },
            Transform::from_xy(200.0, -200.0).with_rotation_z(0.75),
        ))
        .id();

    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let mapping = world.resource::<ExtractedViews>().as_slice()[0]
        .mapping_2d()
        .unwrap();
    assert!(
        mapping
            .clip_to_world(Vec2::ZERO)
            .abs_diff_eq(Vec2::ZERO, 1e-6)
    );
    let placement = world_placement(world, entity, mapping).unwrap();
    let entries = &world.resource::<ExtractedSprites>().tilemaps()[0]
        .chunks
        .entries;
    assert!(
        !entries[&near.chunk()]
            .data
            .may_intersect(mapping, None, true)
    );
    assert!(
        entries[&near.chunk()]
            .data
            .may_intersect(mapping, Some(placement), true)
    );
    assert!(
        !entries[&far.chunk()]
            .data
            .may_intersect(mapping, Some(placement), true)
    );
    let queued = world.resource::<QueuedSpriteItems>().as_slice();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].entity, entity);
    assert!(queued[0].instance.center.abs().cmplt(Vec2::ONE).all());
}

fn camera(height: f32) -> Camera {
    Camera {
        target: RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
        viewport: ViewportRect::new(13, 17, 100, 100),
        projection: nara_render_data::CameraProjection::Orthographic {
            height,
            zoom: 1.0,
            near: 0.1,
            far: 1000.0,
        },
        ..Default::default()
    }
}
