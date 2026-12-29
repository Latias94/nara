use std::f32::consts::FRAC_PI_4;
use std::path::PathBuf;

use nara_asset::{AssetSlot, add_asset, allocate_anonymous_handle};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::World;
use nara_render_2d::{
    Camera,
    lighting::{Lighting2d, LightingDefaults2d, PointLight2d},
    material::{AlphaMode, SamplerDescriptor},
    sprite::Sprite,
    tilemap::{
        TileAtlasLayout, TileCell, TileCoord, TileDefinition, TileIndex, TileSet, TileSetAsset,
        TileSetMapHandles, TileSetMaps, Tilemap,
    },
};
use nara_render_core::{
    Extent2d, PostProcessMode, RenderImage2d, RenderImagePacket, image::ImageAsset,
};
use nara_render_data::{
    DirectionalLight2d, Emissive2d, LightInfluence2d, LightMaskChannel2d, LightSurface2d,
    LocalLightOptics2d,
};
use nara_render_host::write_rgba8_png;
use nara_scene::spatial::Transform;

use super::{HdrFrame, PIXEL_CENTER, Probe, TOLERANCE, assert_pixel, finish, rectangle, scene};
use crate::normal_map_lighting::{fixture_for, image_asset, normal_pixel};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn tileset_companion_maps_drive_lighting_and_isolate_colocated_sprite() {
    let (mut app, image, _) = scene(Color::BLACK);
    let world = app.world_mut().unwrap();

    // 2x1 atlas:
    //   tile 0 = sculpted normal tilted toward +X key light (aligned with half-vector), warm gold
    //            specular [255, 160, 32, 200], full R mask
    //   tile 1 = sculpted normal tilted away (-X), matte low specular, dim mask (64/255 in R)
    let albedo = image_asset(world, 2, 1, [[220, 220, 220, 255], [220, 220, 220, 255]]);
    let normal = image_asset(
        world,
        2,
        1,
        [
            normal_pixel(Vec3::new(0.55, 0.0, 0.835)),
            normal_pixel(Vec3::new(-0.85, 0.0, 0.527)),
        ],
    );
    let specular = image_asset(world, 2, 1, [[255, 160, 32, 200], [16, 16, 16, 240]]);
    let mask = image_asset(world, 2, 1, [[255, 255, 255, 255], [64, 255, 255, 255]]);

    let ts_asset = TileSetAsset {
        auto_layers: vec![],
        image: "0193f100-9000-7000-8000-000000000001".parse().unwrap(),
        maps: TileSetMaps {
            normal_map: Some("0193f100-9000-7000-8000-000000000002".parse().unwrap()),
            specular_roughness_map: Some("0193f100-9000-7000-8000-000000000003".parse().unwrap()),
            mask_map: Some("0193f100-9000-7000-8000-000000000004".parse().unwrap()),
        },
        layout: TileAtlasLayout::grid(Vec2::ONE, 2, 1),
        animations: Vec::new(),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        tiles: vec![TileDefinition::default(); 2],
        terrains: Vec::new(),
        rules: Vec::new(),
    };
    let flat_tileset = add_asset(
        world,
        TileSet::from_image(albedo, ts_asset.layout.clone())
            .with_sampler(SamplerDescriptor::NEAREST_CLAMP)
            .with_alpha_mode(AlphaMode::Opaque),
    )
    .unwrap();
    let mapped_tileset = add_asset(
        world,
        TileSet::from_asset_with_maps(
            albedo,
            &ts_asset,
            TileSetMapHandles {
                normal_map: Some(normal),
                specular_roughness_map: Some(specular),
                mask_map: Some(mask),
            },
        )
        .unwrap()
        .with_alpha_mode(AlphaMode::Opaque),
    )
    .unwrap();

    // 1. Flat mapless tilemap (left, x in [-3.5, -2.3])
    let pos_flat = PIXEL_CENTER + Vec2::new(-2.9, 1.0);
    let mut flat_map = Tilemap::new(Vec2::splat(1.2)).with_tileset(flat_tileset);
    flat_map.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
    world.spawn((
        flat_map,
        Transform::from_translation((pos_flat - Vec2::splat(0.6)).extend(0.0)),
    ));

    // 2. Companion-mapped tilemap with NO LightSurface2d component (center, 3 cells):
    //    cell (0,0) = tile 0 (normal +X, glossy gold specular, full R mask)
    //    cell (1,0) = tile 1 (normal -X, matte, 0.25 R mask)
    //    cell (2,0) = tile 0 with flip_x=true (mirrored normal -> -X!)
    let pos_mapped_origin = PIXEL_CENTER + Vec2::new(-1.5, 1.0) - Vec2::splat(0.6);
    let pos_toward = pos_mapped_origin + Vec2::new(0.6, 0.6);
    let pos_away = pos_mapped_origin + Vec2::new(1.8, 0.6);
    let pos_flipped = pos_mapped_origin + Vec2::new(3.0, 0.6);
    let mut mapped_map = Tilemap::new(Vec2::splat(1.2)).with_tileset(mapped_tileset);
    mapped_map.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(0)));
    mapped_map.set_cell(TileCoord::new(1, 0), TileCell::new(TileIndex::new(1)));
    mapped_map.set_cell(
        TileCoord::new(2, 0),
        TileCell::new(TileIndex::new(0)).with_flip(true, false),
    );
    let mapped_entity = world
        .spawn((
            mapped_map,
            Transform::from_translation(pos_mapped_origin.extend(0.0)),
        ))
        .id();

    // 3. Co-located Entity: BOTH a companion-mapped Tilemap AND a flat white Sprite on the EXACT
    //    same Entity (bottom row)! Also a standalone reference Sprite right next to it.
    let pos_colocated_sprite = PIXEL_CENTER + Vec2::new(-1.6, -1.6);
    // Cell (1, 0) with tile_size 1.2 has local center (1.5 * 1.2, 0.5 * 1.2) = (1.8, 0.6).
    let pos_colocated_tile = pos_colocated_sprite + Vec2::new(1.8, 0.6);
    let pos_standalone_sprite = PIXEL_CENTER + Vec2::new(2.0, -1.6);
    let mut colocated_map = Tilemap::new(Vec2::splat(1.2)).with_tileset(mapped_tileset);
    colocated_map.set_cell(TileCoord::new(1, 0), TileCell::new(TileIndex::new(0)));
    world.spawn((
        Sprite::from_color(
            Vec2::splat(1.2),
            Color::rgb(220.0 / 255.0, 220.0 / 255.0, 220.0 / 255.0),
        )
        .with_alpha_mode(AlphaMode::Opaque),
        colocated_map,
        Transform::from_translation(pos_colocated_sprite.extend(0.0)),
    ));
    rectangle(
        world,
        pos_standalone_sprite,
        Vec2::splat(1.2),
        Color::rgb(220.0 / 255.0, 220.0 / 255.0, 220.0 / 255.0),
    );

    // Directional key light shining from +X (direction NEG_X) modulated by mask channel R!
    world.spawn((
        DirectionalLight2d {
            direction: Vec2::NEG_X,
            elevation: FRAC_PI_4,
            intensity: 0.75,
            casts_shadows: false,
            ..Default::default()
        },
        LightInfluence2d {
            mask_channel: LightMaskChannel2d::R,
            ..Default::default()
        },
    ));

    let mut probe = Probe::new(app, image);
    let frame = HdrFrame::read(&mut probe);

    let flat_px = frame.at(pos_flat);
    let toward_px = frame.at(pos_toward);
    let away_px = frame.at(pos_away);
    let flipped_px = frame.at(pos_flipped);
    let colocated_sprite_px = frame.at(pos_colocated_sprite);
    let colocated_tile_px = frame.at(pos_colocated_tile);
    let standalone_sprite_px = frame.at(pos_standalone_sprite);

    eprintln!(
        "W107-C GPU HDR readback: flat={flat_px:?}, toward={toward_px:?}, away={away_px:?}, flipped={flipped_px:?}, colocated_sprite={colocated_sprite_px:?}, standalone_sprite={standalone_sprite_px:?}, colocated_tile={colocated_tile_px:?}"
    );

    // 1. Directional normal + gold specular delta vs flat mapless tilemap!
    //    Toward-light tile gets stronger diffuse + gold specular (R > B!), so R significantly exceeds flat.
    assert!(
        toward_px[0] - flat_px[0] > 0.25,
        "companion normal+specular tile must be markedly brighter than flat tile: toward={toward_px:?} vs flat={flat_px:?}"
    );
    //    Gold specular_roughness_map ([255, 160, 32, 200]) without LightSurface2d proves
    //    zero-multiplication trap is fixed: R channel strictly exceeds B channel on neutral-gray albedo!
    assert!(
        toward_px[0] - toward_px[2] > 0.15,
        "TileSet specular_roughness_map must produce colored specular without LightSurface2d: {toward_px:?}"
    );
    //    Away-from-light tile is dark (normal faces away + R mask 0.25).
    assert!(
        flat_px[0] - away_px[0] > 0.35,
        "away-facing masked tile must be markedly darker than flat: away={away_px:?} vs flat={flat_px:?}"
    );
    //    Flipped tile mirrors its tangent normal basis so it faces away from the +X light!
    assert!(
        toward_px[0] - flipped_px[0] > 0.45,
        "flip_x tile must mirror tangent normal basis: toward={toward_px:?} vs flipped={flipped_px:?}"
    );

    // 2. Co-located Sprite isolation (P1-C3): ZERO bleed from TileSet normal, specular, OR mask!
    assert_pixel(
        colocated_sprite_px,
        standalone_sprite_px,
        TOLERANCE,
        "co-located Sprite on same entity must receive zero TileSet surface bleed",
    );
    //    Meanwhile, the Tilemap on that EXACT SAME entity gets full TileSet relief + specular!
    assert!(
        colocated_tile_px[0] - colocated_sprite_px[0] > 0.25,
        "same-entity tilemap must still render with TileSet maps: tile={colocated_tile_px:?}, sprite={colocated_sprite_px:?}"
    );

    // 3. Per-slot LightSurface2d Pending override: entity's Pending normal_map MUST NOT fall back
    //    to TileSet's tilted normal (renders flat normal instead while still inheriting TileSet specular/mask).
    let pending_normal = allocate_anonymous_handle::<ImageAsset>().unwrap();
    probe.edit(|world| {
        world.entity_mut(mapped_entity).insert(LightSurface2d {
            normal_map: Some(AssetSlot::handle(pending_normal)),
            ..Default::default()
        });
    });
    let pending_frame = HdrFrame::read(&mut probe);
    let pending_toward = pending_frame.at(pos_toward);
    assert!(
        toward_px[0] - pending_toward[0] > 0.15,
        "Pending entity LightSurface2d.normal_map must override (not fall back to) TileSet normal: ready={toward_px:?}, pending={pending_toward:?}"
    );

    // 4. Mask map verification with Emissive2d on TileSet (no LightSurface2d):
    //    tile 0 mask.r = 1.0 -> full emission, tile 1 mask.r = 64/255 -> ~25% emission!
    probe.edit(|world| {
        world.entity_mut(mapped_entity).remove::<LightSurface2d>();
        world.entity_mut(mapped_entity).insert(Emissive2d {
            color: Color::rgb(0.0, 0.0, 1.0),
            intensity: 0.4,
            mask_channel: LightMaskChannel2d::R,
            ..Default::default()
        });
    });
    let emissive_frame = HdrFrame::read(&mut probe);
    let em_full = emissive_frame.at(pos_toward)[2] - toward_px[2];
    let em_quarter = emissive_frame.at(pos_away)[2] - away_px[2];
    assert!(
        (em_full - 0.4).abs() < 0.03 && (em_quarter - 0.4 * (64.0 / 255.0)).abs() < 0.03,
        "TileSet mask_map must modulate emission per tile: full={em_full}, quarter={em_quarter}"
    );

    finish(probe);

    // Optional visual comparison PNG artifact (enabled when NARA_W107_TILESET_PNG is set).
    if let Some(path) = std::env::var_os("NARA_W107_TILESET_PNG").map(PathBuf::from) {
        render_tileset_comparison_png(&path);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn tileset_companion_maps_animated_tile_does_not_bleed_specular_across_atlas() {
    use nara_render_2d::tilemap::TileAnimationFrame;

    let (mut app, image, _) = scene(Color::BLACK);
    let world = app.world_mut().unwrap();

    // 2x1 atlas with LINEAR_CLAMP:
    //   tile 0 = zero specular [0, 0, 0, 255]
    //   tile 1 = bright glossy specular [255, 255, 255, 25]
    // Without `surface_atlas_bounds` populated in `quad.wesl::vs_main`, sampling near the right
    // edge of animated tile 0 (u ~ 0.475) linearly blends texel 0 (u = 0.25) with adjacent tile 1
    // (u = 0.75) and leaks strong specular radiance across the atlas cell boundary.
    let albedo = image_asset(world, 2, 1, [[32, 32, 32, 255], [32, 32, 32, 255]]);
    let flat_normal = image_asset(world, 2, 1, [[128, 128, 255, 255], [128, 128, 255, 255]]);
    let specular = image_asset(world, 2, 1, [[0, 0, 0, 255], [255, 255, 255, 25]]);
    let layout = TileAtlasLayout::grid(Vec2::ONE, 2, 1);

    let anim_frames_0 = vec![
        TileAnimationFrame {
            tile_id: 0,
            duration_ms: 10_000,
        },
        TileAnimationFrame {
            tile_id: 1,
            duration_ms: 10_000,
        },
    ];
    let anim_frames_1 = vec![
        TileAnimationFrame {
            tile_id: 1,
            duration_ms: 10_000,
        },
        TileAnimationFrame {
            tile_id: 0,
            duration_ms: 10_000,
        },
    ];

    let ref_tileset = add_asset(
        world,
        TileSet::from_image(albedo, layout.clone())
            .with_sampler(SamplerDescriptor::LINEAR_CLAMP)
            .with_alpha_mode(AlphaMode::Opaque)
            .with_tile_animation(0, anim_frames_0.clone())
            .unwrap(),
    )
    .unwrap();
    let spec_only_tileset = add_asset(
        world,
        TileSet::from_image(albedo, layout.clone())
            .with_sampler(SamplerDescriptor::LINEAR_CLAMP)
            .with_alpha_mode(AlphaMode::Opaque)
            .with_specular_roughness_map(specular)
            .with_tile_animation(0, anim_frames_0.clone())
            .unwrap()
            .with_tile_animation(1, anim_frames_1)
            .unwrap(),
    )
    .unwrap();
    let normal_and_spec_tileset = add_asset(
        world,
        TileSet::from_image(albedo, layout)
            .with_sampler(SamplerDescriptor::LINEAR_CLAMP)
            .with_alpha_mode(AlphaMode::Opaque)
            .with_normal_map(flat_normal)
            .with_specular_roughness_map(specular)
            .with_tile_animation(0, anim_frames_0)
            .unwrap(),
    )
    .unwrap();

    let tile_size = Vec2::splat(1.6);
    let spawn_single = |world: &mut World, origin: Vec2, tileset, tile_id: u32| {
        let mut map = Tilemap::new(tile_size).with_tileset(tileset);
        map.set_cell(TileCoord::new(0, 0), TileCell::new(TileIndex::new(tile_id)));
        world.spawn((map, Transform::from_translation(origin.extend(0.0))));
    };

    let origin_ref = PIXEL_CENTER + Vec2::new(-2.6, 0.2);
    let origin_spec_only = PIXEL_CENTER + Vec2::new(1.0, 0.2);
    let origin_normal_spec = PIXEL_CENTER + Vec2::new(-2.6, -1.8);
    let origin_active_spec = PIXEL_CENTER + Vec2::new(1.0, -1.8);

    spawn_single(world, origin_ref, ref_tileset, 0);
    spawn_single(world, origin_spec_only, spec_only_tileset, 0);
    spawn_single(world, origin_normal_spec, normal_and_spec_tileset, 0);
    spawn_single(world, origin_active_spec, spec_only_tileset, 1);

    // Nearly overhead directional light produces uniform diffuse + strong specular when active.
    world.spawn(DirectionalLight2d {
        direction: Vec2::NEG_X,
        elevation: std::f32::consts::FRAC_PI_2 - 0.12,
        intensity: 2.0,
        casts_shadows: false,
        ..Default::default()
    });

    let mut probe = Probe::new(app, image);
    let frame = HdrFrame::read(&mut probe);

    // Probe near the right edge of tile 0 (u = 0.5 * 1.52 / 1.6 = 0.475), adjacent to tile 1.
    let edge_offset = Vec2::new(1.52, 0.8);
    let ref_px = frame.at(origin_ref + edge_offset);
    let spec_only_px = frame.at(origin_spec_only + edge_offset);
    let normal_spec_px = frame.at(origin_normal_spec + edge_offset);
    let active_spec_px = frame.at(origin_active_spec + edge_offset);

    assert_pixel(
        spec_only_px,
        ref_px,
        TOLERANCE,
        "animated specular-only tile must not bleed adjacent atlas cell specular",
    );
    assert_pixel(
        normal_spec_px,
        ref_px,
        TOLERANCE,
        "animated normal+specular tile must not bleed adjacent atlas cell specular",
    );
    assert!(
        active_spec_px[0] - ref_px[0] > 0.5,
        "animated tile 1 must still exhibit strong specular response: active={active_spec_px:?} vs ref={ref_px:?}"
    );

    finish(probe);
}

fn render_tileset_comparison_png(path: &PathBuf) {
    const W: u32 = 768;
    const H: u32 = 256;
    const VH: f32 = 6.0;

    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(W, H).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    let (mut app, camera) = fixture_for(image, VH);
    let world = app.world_mut().unwrap();
    world.get_mut::<Camera>(camera).unwrap().clear_color = Some(Color::from_hex(0x0c1320));
    world.insert_resource(LightingDefaults2d(Lighting2d {
        ambient: Color::rgb(0.14, 0.17, 0.22),
    }));

    // 64x32 atlas (2 tiles of 32x32):
    //   tile 0: beveled stone tile with bronze central boss
    //   tile 1: carved diamond tile with metallic specular inlay
    let make_tex = |world: &mut World, f: &dyn Fn(u32, u32) -> [u8; 4]| {
        let pixels = (0..32u32).flat_map(|y| (0..64u32).map(move |x| f(x, y)));
        image_asset(world, 64, 32, pixels)
    };

    let albedo = make_tex(world, &|x, y| {
        let tile = x / 32;
        let lx = x % 32;
        let ly = y;
        let border = lx <= 1 || lx >= 30 || ly <= 1 || ly >= 30;
        if border {
            return [38, 44, 54, 255];
        }
        let dx = lx as f32 - 15.5;
        let dy = ly as f32 - 15.5;
        let r = (dx * dx + dy * dy).sqrt();
        if tile == 0 {
            if r < 6.5 {
                [176, 134, 88, 255]
            } else {
                [112, 120, 132, 255]
            }
        } else if (dx.abs() + dy.abs()) < 9.5 {
            [158, 174, 192, 255]
        } else {
            [96, 108, 122, 255]
        }
    });

    let normal = make_tex(world, &|x, y| {
        let tile = x / 32;
        let lx = x % 32;
        let ly = y;
        let dx = (lx as f32 - 15.5) / 15.5;
        let dy = (ly as f32 - 15.5) / 15.5;
        let bevel_x = if lx <= 4 {
            -0.75
        } else if lx >= 27 {
            0.75
        } else {
            0.0
        };
        let bevel_y = if ly <= 4 {
            0.75
        } else if ly >= 27 {
            -0.75
        } else {
            0.0
        };
        let (nx, ny) = if tile == 0 {
            let r = (dx * dx + dy * dy).sqrt();
            if r < 0.45 && r > 0.01 {
                (dx * 1.6, -dy * 1.6)
            } else {
                (bevel_x, bevel_y)
            }
        } else {
            let d = dx.abs() + dy.abs();
            if d < 0.62 {
                (dx.signum() * 0.72, -dy.signum() * 0.72)
            } else {
                (bevel_x, bevel_y)
            }
        };
        normal_pixel(Vec3::new(nx, ny, 0.72))
    });

    let spec = make_tex(world, &|x, y| {
        let tile = x / 32;
        let lx = (x % 32) as f32 - 15.5;
        let ly = y as f32 - 15.5;
        let r = (lx * lx + ly * ly).sqrt();
        if tile == 0 && r < 6.5 {
            [255, 210, 110, 56]
        } else if tile == 1 && (lx.abs() + ly.abs()) < 9.5 {
            [180, 230, 255, 64]
        } else {
            [45, 50, 58, 210]
        }
    });

    let mask = make_tex(world, &|x, y| {
        let tile = x / 32;
        let lx = (x % 32) as f32 - 15.5;
        let ly = y as f32 - 15.5;
        let highlight = if tile == 0 {
            (lx * lx + ly * ly).sqrt() < 6.5
        } else {
            (lx.abs() + ly.abs()) < 9.5
        };
        let r_ch = if highlight { 255 } else { 190 };
        [r_ch, 255, 255, 255]
    });

    let layout = TileAtlasLayout::grid(Vec2::splat(32.0), 2, 1);
    let flat_set = add_asset(
        world,
        TileSet::from_image(albedo, layout.clone())
            .with_sampler(SamplerDescriptor::LINEAR_CLAMP)
            .with_alpha_mode(AlphaMode::Opaque),
    )
    .unwrap();
    let mapped_set = add_asset(
        world,
        TileSet::from_image(albedo, layout)
            .with_sampler(SamplerDescriptor::LINEAR_CLAMP)
            .with_alpha_mode(AlphaMode::Opaque)
            .with_normal_map(normal)
            .with_specular_roughness_map(spec)
            .with_mask_map(mask),
    )
    .unwrap();

    let build_panel_map = |tileset| {
        let mut map = Tilemap::new(Vec2::splat(1.25)).with_tileset(tileset);
        for y in 0..4 {
            for x in 0..4 {
                let tile = TileIndex::new(((x + y) & 1) as u32);
                map.set_cell(TileCoord::new(x, y), TileCell::new(tile));
            }
        }
        map
    };

    // Panel 1 (left): Flat mapless tilemap
    world.spawn((build_panel_map(flat_set), Transform::from_xy(-8.4, -2.5)));

    // Panel 2 (center): TileSet companion maps (normal + specular_roughness + mask), NO LightSurface2d!
    world.spawn((build_panel_map(mapped_set), Transform::from_xy(-2.5, -2.5)));

    // Panel 3 (right): Co-located Entity with companion-mapped Tilemap + flat white Sprite overlay!
    // Center the 4x4 grid around local (0, 0) so both the Tilemap and the co-located Sprite share
    // the exact same Entity center at (5.9, 0.0).
    let mut panel3_map = Tilemap::new(Vec2::splat(1.25))
        .with_tileset(mapped_set)
        .with_layer(0);
    for y in -2i32..2 {
        for x in -2i32..2 {
            let tile = TileIndex::new(((x + y).rem_euclid(2)) as u32);
            panel3_map.set_cell(TileCoord::new(x, y), TileCell::new(tile));
        }
    }
    world.spawn((
        panel3_map,
        Sprite::from_color(Vec2::new(2.2, 2.2), Color::rgb(0.86, 0.88, 0.92))
            .with_layer(2)
            .with_alpha_mode(AlphaMode::Opaque),
        Transform::from_xy(5.9, 0.0),
    ));

    // Warm key directional light from top-right + crisp specular point light over each panel.
    world.spawn((
        DirectionalLight2d {
            direction: Vec2::new(-0.85, -0.52).normalize(),
            elevation: 0.42,
            color: Color::rgb(1.0, 0.90, 0.78),
            intensity: 1.05,
            casts_shadows: false,
            ..Default::default()
        },
        LightInfluence2d {
            mask_channel: LightMaskChannel2d::R,
            ..Default::default()
        },
    ));
    for x in [-5.9, 0.0, 5.9] {
        world.spawn((
            PointLight2d {
                color: Color::rgb(0.85, 0.94, 1.0),
                intensity: 1.35,
                radius: 4.5,
            },
            LocalLightOptics2d {
                height: Some(1.6),
                ..Default::default()
            },
            Transform::from_xy(x + 0.9, 0.9),
        ));
    }

    let mut probe = Probe::new(app, image);
    let _ = probe.frame();
    let (pixels, _) = probe.frame();
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).unwrap();
    }
    write_rgba8_png(path, W, H, &pixels).unwrap();
    eprintln!(
        "Wrote W107-C TileSet companion maps comparison PNG to {}",
        path.display()
    );
    finish(probe);
}
