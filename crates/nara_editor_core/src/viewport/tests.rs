use super::*;

fn assert_near(actual: Vec2, expected: Vec2) {
    assert!(
        actual.abs_diff_eq(expected, 0.0001),
        "expected {expected:?}, got {actual:?}"
    );
}

#[test]
fn clip_projection_agrees_with_logical_picking_at_rounded_raster_sizes() {
    let logical = Vec2::new(321.25, 241.75);
    let camera = ViewportCamera2D::new(
        PanelSize::new(logical.x, logical.y).unwrap(),
        WorldPoint(Vec2::new(20.0, -10.0)),
        2.25,
    )
    .unwrap();
    let projection = camera.world_to_clip_matrix().unwrap();
    let world = WorldPoint(camera.center().0 + Vec2::new(22.0, 35.0));
    let clip = projection.transform_point2(world.0);
    assert!(clip.y > 0.0);
    let panel = camera.world_to_panel(world).unwrap().0;
    assert!(panel.y < logical.y * 0.5);

    for dpi in [1.0, 1.25, 1.5, 2.0] {
        let raster = (logical * dpi).round();
        let physical = (clip * FLIP_Y + Vec2::ONE) * 0.5 * raster;
        assert_near(physical, panel * raster / logical);
    }
}

#[test]
fn unified_2d_pick_policy_handles_draw_order_empty_tiles_alpha_masks_locks_and_zoom() {
    use std::sync::Arc;

    use nara_core::{Affine2, EntityUuid};

    let uuid = |n: u16| -> EntityUuid {
        format!("80b87da8-b82a-4a5f-90d0-ab6ea399{n:04x}")
            .parse()
            .unwrap()
    };
    let lower_tiles_id = uuid(1);
    let sprite_id = uuid(2);
    let upper_tiles_id = uuid(3);
    let donut_id = uuid(4);
    let clipped_id = uuid(5);
    let locked_id = uuid(6);

    let tile_bounds = LocalBounds2D::new(Vec2::ZERO, Vec2::splat(32.0)).unwrap();
    let mut lower_tiles = PickEntry2D::new(
        lower_tiles_id,
        tile_bounds,
        Affine2::IDENTITY,
        PickOrder2D {
            layer: 0,
            ..PickOrder2D::default()
        },
    )
    .unwrap();
    lower_tiles.tile_grid = Some(PickTileGrid2D {
        tile_size: Vec2::splat(16.0),
        origin_x: 0,
        origin_y: 0,
        width: 2,
        height: 2,
        cells: Arc::from([1u16, 1, 1, 1]),
    });

    let mut upper_tiles = PickEntry2D::new(
        upper_tiles_id,
        tile_bounds,
        Affine2::IDENTITY,
        PickOrder2D {
            layer: 2,
            ..PickOrder2D::default()
        },
    )
    .unwrap();
    upper_tiles.tile_grid = Some(PickTileGrid2D {
        tile_size: Vec2::splat(16.0),
        origin_x: 0,
        origin_y: 0,
        width: 2,
        height: 2,
        cells: Arc::from([1u16, 0, 1, 1]),
    });

    let mut sprite = PickEntry2D::new(
        sprite_id,
        LocalBounds2D::new(Vec2::splat(-16.0), Vec2::splat(16.0)).unwrap(),
        Affine2::from_translation(Vec2::splat(16.0)),
        PickOrder2D {
            layer: 1,
            ..PickOrder2D::default()
        },
    )
    .unwrap();

    // 4x4 RGBA8 donut sprite with transparent 2x2 center hole covering [0, 32] x [0, 32] at layer 3.
    let mut rgba = vec![255u8; 4 * 4 * 4];
    for y in 1..3 {
        for x in 1..3 {
            rgba[(y * 4 + x) * 4 + 3] = 0;
        }
    }
    let mut donut = PickEntry2D::new(
        donut_id,
        LocalBounds2D::new(Vec2::splat(-16.0), Vec2::splat(16.0)).unwrap(),
        Affine2::from_translation(Vec2::splat(16.0)),
        PickOrder2D {
            layer: 3,
            ..PickOrder2D::default()
        },
    )
    .unwrap();
    donut.alpha_mask = Some(PickAlphaMask2D {
        width: 4,
        height: 4,
        rgba8: Arc::from(rgba),
        uv_min: Vec2::ZERO,
        uv_max: Vec2::ONE,
        flip_x: false,
        flip_y: false,
        tint_alpha: 1.0,
    });

    let mut clipped = PickEntry2D::new(
        clipped_id,
        LocalBounds2D::new(Vec2::splat(-16.0), Vec2::splat(16.0)).unwrap(),
        Affine2::from_translation(Vec2::splat(16.0)),
        PickOrder2D {
            layer: 4,
            ..PickOrder2D::default()
        },
    )
    .unwrap();
    clipped.clip_masks.push(PickClipMask2D {
        world_from_local: Affine2::from_translation(Vec2::new(4.0, 28.0)),
        size: Vec2::splat(8.0),
        corner_radius: 0.0,
        inverted: false,
    });

    let mut locked = PickEntry2D::new(
        locked_id,
        LocalBounds2D::new(Vec2::splat(-16.0), Vec2::splat(16.0)).unwrap(),
        Affine2::from_translation(Vec2::splat(16.0)),
        PickOrder2D {
            layer: 5,
            ..PickOrder2D::default()
        },
    )
    .unwrap();
    locked.locked = true;

    let policy = Pick2dPolicy::default();
    let entries = [
        lower_tiles.clone(),
        sprite.clone(),
        upper_tiles.clone(),
        donut.clone(),
        clipped.clone(),
        locked.clone(),
    ];

    // Across arbitrary viewport zoom & pan scales, hits stay identical.
    let panel = PanelSize::new(320.0, 240.0).unwrap();
    for (center, zoom) in [
        (Vec2::splat(16.0), 1.0_f32),
        (Vec2::new(8.0, 24.0), 0.5),
        (Vec2::new(20.0, 12.0), 2.5),
        (Vec2::new(14.5, 17.25), 5.0),
    ] {
        let camera = ViewportCamera2D::new(panel, WorldPoint(center), zoom).unwrap();
        let pick_world = |world: Vec2, p: Pick2dPolicy, list: &[PickEntry2D]| {
            let cursor = camera.world_to_panel(WorldPoint(world)).unwrap();
            camera.pick_with_policy(cursor, list, p)
        };

        // Inside clipped mask at (4, 28): locked skipped -> clipped wins.
        assert_eq!(
            pick_world(Vec2::new(4.0, 28.0), policy, &entries),
            Some(clipped_id)
        );
        // With skip_locked = false, locked wins everywhere inside the quad.
        assert_eq!(
            pick_world(
                Vec2::new(16.0, 16.0),
                policy.with_skip_locked(false),
                &entries
            ),
            Some(locked_id)
        );
        // Outside clip mask on donut opaque border at (2, 2): donut wins.
        assert_eq!(
            pick_world(Vec2::new(2.0, 2.0), policy, &entries),
            Some(donut_id)
        );
        // Inside donut transparent hole at (12, 12) (cell (0,0) occupied in upper_tiles):
        // passes through donut -> hits upper_tiles (layer 2).
        assert_eq!(
            pick_world(Vec2::new(12.0, 12.0), policy, &entries),
            Some(upper_tiles_id)
        );
        // Inside donut transparent hole AND empty cell (1,0) of upper_tiles at (20, 12):
        // passes through donut and empty tile -> hits sprite (layer 1).
        assert_eq!(
            pick_world(Vec2::new(20.0, 12.0), policy, &entries),
            Some(sprite_id)
        );
        // Disabling alpha cutoff lets donut win at its transparent hole (20, 12).
        assert_eq!(
            pick_world(
                Vec2::new(20.0, 12.0),
                policy.with_alpha_threshold(None),
                &entries,
            ),
            Some(donut_id)
        );
        // Disabling clip mask lets clipped win at (20, 12).
        assert_eq!(
            pick_world(
                Vec2::new(20.0, 12.0),
                policy.with_respect_masks(false),
                &entries,
            ),
            Some(clipped_id)
        );
    }

    // Swapping sprite & two tilemap layer orders flips the winner deterministically.
    let camera = ViewportCamera2D::new(panel, WorldPoint(Vec2::splat(16.0)), 2.0).unwrap();
    let occupied_cursor = camera
        .world_to_panel(WorldPoint(Vec2::new(8.0, 8.0)))
        .unwrap();
    let empty_cursor = camera
        .world_to_panel(WorldPoint(Vec2::new(24.0, 8.0)))
        .unwrap();
    let mut layer_entries = [lower_tiles.clone(), sprite.clone(), upper_tiles.clone()];
    assert_eq!(
        camera.pick_with_policy(occupied_cursor, &layer_entries, policy),
        Some(upper_tiles_id)
    );
    assert_eq!(
        camera.pick_with_policy(empty_cursor, &layer_entries, policy),
        Some(sprite_id)
    );

    sprite.order.layer = 10;
    layer_entries[1] = sprite.clone();
    assert_eq!(
        camera.pick_with_policy(occupied_cursor, &layer_entries, policy),
        Some(sprite_id)
    );

    lower_tiles.order.layer = 20;
    layer_entries[0] = lower_tiles;
    assert_eq!(
        camera.pick_with_policy(occupied_cursor, &layer_entries, policy),
        Some(lower_tiles_id)
    );
    assert_eq!(
        camera.pick_with_policy(empty_cursor, &layer_entries, policy),
        Some(lower_tiles_id)
    );
}
