use super::*;

fn sprite(name: &str, w: u32, h: u32) -> SpriteAtlasInput {
    SpriteAtlasInput::new(name, w, h, vec![255; (w * h * 4) as usize])
}
fn compact() -> SpriteAtlasPackConfig {
    SpriteAtlasPackConfig {
        max_page_width: 8,
        max_page_height: 8,
        padding: 0,
        extrude: 0,
        ..Default::default()
    }
}

#[test]
fn canonical_order_and_maximal_free_rectangles() {
    let mut inputs = [
        sprite("z", 3, 3),
        sprite("a", 3, 3),
        sprite("tall", 2, 8),
        sprite("wide", 6, 5),
    ];
    let atlas = pack_sprite_atlas(&inputs, compact()).unwrap();
    assert_eq!(atlas.pages.len(), 1);
    assert_eq!(atlas.entries["a"].pixel_rect, [2, 5, 3, 3]);
    assert_eq!(atlas.entries["z"].pixel_rect, [5, 5, 3, 3]);
    inputs.reverse();
    let reversed = pack_sprite_atlas(&inputs, compact()).unwrap();
    assert_eq!(atlas, reversed);
    assert_eq!(
        atlas.pages[0].to_png().unwrap(),
        reversed.pages[0].to_png().unwrap()
    );
}

#[test]
fn non_power_of_two_pages_keep_mixed_sprites_disjoint() {
    let config = SpriteAtlasPackConfig {
        max_page_width: 47,
        max_page_height: 39,
        power_of_two: false,
        padding: 1,
        extrude: 1,
        ..Default::default()
    };
    let mut inputs: Vec<_> = (1..=90)
        .map(|i| {
            let mut input = sprite(&i.to_string(), 1 + (i * 7) % 13, 1 + (i * 11) % 17);
            input.rgba.fill(i as u8);
            input
        })
        .collect();
    let atlas = pack_sprite_atlas(&inputs, config).unwrap();
    assert!(atlas.pages.len() > 1);
    for input in &inputs {
        let entry = atlas.entries[&input.name];
        let page = &atlas.pages[entry.page_index];
        assert!(page.width <= 47 && page.height <= 39);
        let [x, y, w, h] = entry.pixel_rect;
        assert!(entry.uv_region.is_valid_uv());
        for row in y - 2..y + h + 2 {
            for col in x - 2..x + w + 2 {
                let gutter = row == y - 2 || row == y + h + 1 || col == x - 2 || col == x + w + 1;
                let offset = ((row * page.width + col) * 4) as usize;
                let expected = if gutter { 0 } else { input.rgba[0] };
                assert_eq!(&page.rgba[offset..offset + 4], &[expected; 4]);
            }
        }
    }
    inputs.rotate_left(13);
    assert_eq!(atlas, pack_sprite_atlas(&inputs, config).unwrap());
}

#[test]
fn pages_and_flipbooks_respect_texture_boundaries() {
    let inputs = [sprite("a", 8, 8), sprite("b", 8, 8)];
    let mut config = compact();
    let atlas = pack_sprite_atlas(&inputs, config).unwrap();
    assert_eq!(atlas.pages.len(), 2);
    assert_eq!(atlas.entries["b"].page_index, 1);
    assert!(matches!(
        atlas.build_flipbook(&[clip()]),
        Err(SpriteAtlasError::MixedPages)
    ));
    config.max_pages = 1;
    assert!(matches!(
        pack_sprite_atlas(&inputs, config),
        Err(SpriteAtlasError::PageLimit)
    ));
}

fn clip() -> AtlasClipSpec {
    AtlasClipSpec {
        name: "walk".into(),
        mode: PlaybackMode::PingPong,
        frames: vec![
            ("a".into(), Duration::from_millis(25)),
            ("b".into(), Duration::from_millis(50)),
        ],
    }
}

#[test]
fn builds_validated_timed_flipbooks() {
    let atlas = pack_sprite_atlas(&[sprite("a", 2, 2), sprite("b", 2, 2)], compact()).unwrap();
    let set = atlas.build_flipbook(&[clip()]).unwrap();
    let walk = set.get("walk").unwrap();
    assert_eq!(walk.mode(), PlaybackMode::PingPong);
    assert_eq!(walk.duration(), Duration::from_millis(75));
    assert_eq!(walk.frames()[1].region().min, Vec2::new(0.5, 0.));
    let mut bad = clip();
    bad.frames[0].0 = "missing".into();
    assert!(matches!(
        atlas.build_flipbook(&[bad]),
        Err(SpriteAtlasError::UnknownSprite(_))
    ));
    let mut bad = clip();
    bad.frames[0].1 = Duration::ZERO;
    assert!(matches!(
        atlas.build_flipbook(&[bad]),
        Err(SpriteAtlasError::Animation(ClipError::ZeroFrameDuration))
    ));
}

#[test]
fn trim_preserves_anchor_even_outside_crop() {
    let mut input = SpriteAtlasInput::new("a", 8, 4, vec![0; 128]);
    input.rgba[3] = 10;
    input.rgba[4 * (8 + 5) + 3] = 11;
    input.rgba[4 * (16 + 6) + 3] = 200;
    let atlas = pack_sprite_atlas(
        &[input],
        SpriteAtlasPackConfig {
            trim_alpha: true,
            alpha_threshold: 10,
            ..compact()
        },
    )
    .unwrap();
    let entry = atlas.entries["a"];
    assert_eq!(entry.original_size, [8, 4]);
    assert_eq!(entry.trimmed_offset, [5, 1]);
    assert_eq!(entry.trimmed_size, [2, 2]);
    assert_eq!(entry.pivot, Vec2::new(-0.5, 0.5));
    assert_eq!(atlas.pages[0].rgba[3], 11);
    assert_eq!(atlas.pages[0].rgba[15], 200);
}

#[test]
fn transparent_cell_and_border_are_zeroed() {
    let input = SpriteAtlasInput::new("empty", 3, 2, [127, 25, 70, 0].repeat(6));
    let atlas = pack_sprite_atlas(
        &[input],
        SpriteAtlasPackConfig {
            trim_alpha: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(atlas.entries["empty"].trimmed_size, [1, 1]);
    assert_eq!(atlas.pages[0].rgba, vec![0; 8 * 8 * 4]);
}

#[test]
fn extrudes_every_edge_and_corner_leaving_clear_gutters() {
    let pixels = [
        [1, 2, 3, 4],
        [5, 6, 7, 8],
        [9, 10, 11, 12],
        [13, 14, 15, 16],
    ];
    let input = SpriteAtlasInput::new("a", 2, 2, pixels.concat());
    let atlas = pack_sprite_atlas(
        &[input],
        SpriteAtlasPackConfig {
            padding: 1,
            extrude: 2,
            ..compact()
        },
    )
    .unwrap();
    let page = &atlas.pages[0];
    assert_eq!(atlas.entries["a"].pixel_rect, [3, 3, 2, 2]);
    for (i, pixel) in page.rgba.as_chunks::<4>().0.iter().enumerate() {
        let (x, y) = (i % 8, i / 8);
        let expected = if x == 0 || x == 7 || y == 0 || y == 7 {
            [0; 4]
        } else {
            pixels[usize::from(x >= 4) + 2 * usize::from(y >= 4)]
        };
        assert_eq!(*pixel, expected, "pixel ({x},{y})");
    }
    let decoded =
        SpriteAtlasInput::from_png_bytes("copy", &page.to_png().unwrap(), Vec2::ZERO).unwrap();
    assert_eq!(decoded.rgba, page.rgba);
    assert!(encode_rgba8_png(2, 2, &[1]).is_err());
}

#[test]
fn rejects_invalid_inputs_before_allocating_pages() {
    for config in [
        SpriteAtlasPackConfig {
            max_pages: 0,
            ..compact()
        },
        SpriteAtlasPackConfig {
            max_page_height: 8193,
            ..compact()
        },
        SpriteAtlasPackConfig {
            max_page_width: 0,
            ..compact()
        },
        SpriteAtlasPackConfig {
            padding: u32::MAX,
            ..compact()
        },
    ] {
        assert!(matches!(
            pack_sprite_atlas(&[], config),
            Err(SpriteAtlasError::InvalidConfig)
        ));
    }
    for input in [
        sprite("a", 0, 1),
        SpriteAtlasInput::new("a", 1, 1, vec![]),
        SpriteAtlasInput::new("a", 8193, 1, vec![]),
        SpriteAtlasInput {
            pivot: Vec2::NAN,
            ..sprite("a", 1, 1)
        },
    ] {
        assert!(matches!(
            pack_sprite_atlas(&[input], compact()),
            Err(SpriteAtlasError::InvalidSprite(_))
        ));
    }
    let inputs = vec![sprite("a", 1, 1); MAX_SPRITES + 1];
    assert!(matches!(
        pack_sprite_atlas(&inputs, compact()),
        Err(SpriteAtlasError::TooManySprites)
    ));
    assert!(matches!(
        pack_sprite_atlas(&inputs[..2], compact()),
        Err(SpriteAtlasError::DuplicateName(_))
    ));
    assert!(matches!(
        pack_sprite_atlas(
            &[sprite("a", 7, 1)],
            SpriteAtlasPackConfig {
                extrude: 1,
                ..compact()
            }
        ),
        Err(SpriteAtlasError::TooLarge(_))
    ));
    let huge = SpriteAtlasPackConfig {
        max_page_width: 8192,
        max_page_height: 8192,
        padding: 4095,
        ..compact()
    };
    assert!(matches!(
        pack_sprite_atlas(
            &[sprite("a", 1, 1), sprite("b", 1, 1), sprite("c", 1, 1)],
            huge
        ),
        Err(SpriteAtlasError::OutputLimit)
    ));
}
