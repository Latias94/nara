use super::*;

fn pixel(rgba: [u8; 4]) -> ImageAsset {
    ImageAsset::new(
        nara_asset::image::ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        rgba.to_vec(),
    )
    .unwrap()
}

#[test]
fn scalar_layout_and_detail_snapshot_reject_hdr_images() {
    let hdr = ImageAsset::new(
        nara_asset::image::ImageExtent::new(1, 1),
        ImageFormat::Rgba16Float,
        ImageColorSpace::Linear,
        [0x3C00_u16; 4]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect(),
    )
    .unwrap();
    let mut images = MaterialImages::default();
    images.slots[5].image = Some(hdr.clone());
    assert_eq!(
        ScalarLayout::try_new(&images.slots).err(),
        Some(ScalarPackingError::UnsupportedHdrFormat {
            slot: 5,
            format: ImageFormat::Rgba16Float,
        })
    );
    let fallback = ScalarLayout::new(&images.slots);
    assert!(fallback.pages.is_empty());
    assert_eq!(fallback.atlas_size(2048, 256), None);

    let world = World::new();
    let detail = DetailLayer3d {
        albedo: Some(TextureRef::inline(hdr)),
        strength: 1.0,
        ..Default::default()
    };
    assert!(DetailSnapshot::capture(&world, &detail).is_none());
}

#[test]
fn thickness_selects_green_alone_and_beside_transmission_red() {
    let mut images = MaterialImages::default();
    let shared = pixel([51, 153, 0, 255]);
    images.slots[10].image = Some(shared.clone());
    for (thickness, shared_page) in [(pixel([0, 153, 0, 255]), false), (shared, true)] {
        images.slots[11].image = Some(thickness);
        let layout = ScalarLayout::new(&images.slots);
        let sources = ScalarSource::sources(&images.slots, &layout);
        assert_eq!(layout.pages.len(), if shared_page { 1 } else { 2 });
        assert_eq!(layout.pages[0].channels, if shared_page { 3 } else { 1 });
        assert_eq!(
            layout.pages.last().unwrap().channels,
            if shared_page { 3 } else { 2 }
        );
        for (map, channel) in [(3, 0), (4, 1)] {
            let source = sources[map];
            let page = &layout.pages[layout.groups[map].unwrap()];
            let component = (source.filters >> 4) & 3;
            page.visit_mips(|params| {
                assert_eq!(params[0], source.first_texel);
                assert_eq!((params[5] >> (2 * component)) & 3, channel);
            })
            .unwrap();
        }
        assert_eq!(
            sources[3].first_texel == sources[4].first_texel,
            shared_page
        );
    }
}

#[test]
fn oversized_scalar_mips_reject_row_area_and_cumulative_overflow() {
    let mut page = ScalarPage {
        image: pixel([0; 4]).content_hash(),
        slot: 15,
        extent: [u32::MAX, 1],
        mip_count: 1,
        channels: 7,
        wide: true,
        first_word: 0,
    };
    assert_eq!(page.visit_mips(|_| panic!("row overflow")), None);
    page.extent = [u32::MAX; 2];
    assert_eq!(page.visit_mips(|_| panic!("area overflow")), None);
    page.extent = [1, 1];
    page.first_word = u32::MAX - 2;
    assert_eq!(page.visit_mips(|_| {}), Some(u32::MAX));
    page.mip_count = 2;
    assert_eq!(page.visit_mips(|_| {}), None);
}

#[test]
fn transmission_mip_bound_includes_only_enabled_resident_roughness() {
    let mut images = MaterialImages::default();
    let descriptor = Material3dDescriptor {
        roughness: 0.0,
        ior: 1.25,
        ..Default::default()
    };
    let procedural = crate::DetailLayer3d {
        detail_uv_scale: 4.0,
        detail_roughness_strength: 0.25,
        ..Default::default()
    };
    let bound = |images: &MaterialImages| {
        pack_surface(
            images.surface_data(&descriptor),
            procedural.procedural_key(),
        )
        .transmission_lod_fraction()
    };
    let world = World::new();
    let mut layer = DetailLayer3d {
        albedo: Some(TextureRef::inline(pixel([128; 4]))),
        roughness: Some(TextureRef::product(
            nara_asset::AssetProductRef::from_bytes([5; 32]).unwrap(),
        )),
        strength: 0.5,
        ..Default::default()
    };
    images.set_detail(DetailSnapshot::capture(&world, &layer).as_ref());
    assert_eq!(bound(&images), (0.045 + 0.25) * 0.5);
    layer.roughness = Some(TextureRef::inline(pixel([255; 4])));
    images.set_detail(DetailSnapshot::capture(&world, &layer).as_ref());
    assert_eq!(bound(&images), (0.045 + 0.25 + 0.25) * 0.5);
    layer.strength = 1.0;
    layer.roughness_strength = 1.0;
    images.set_detail(DetailSnapshot::capture(&world, &layer).as_ref());
    assert_eq!(bound(&images), 0.5);
}

#[test]
fn authored_detail_shares_the_stock_stride_and_packs_only_active_channels() {
    use nara_asset::image::ImageExtent;
    let image = |value, color_space| {
        TextureRef::inline(
            ImageAsset::with_mips(
                ImageExtent::new(4, 4),
                ImageFormat::Rgba8,
                color_space,
                3,
                vec![value; 84],
            )
            .unwrap(),
        )
    };
    let world = World::new();
    let mut layer = DetailLayer3d {
        albedo: Some(image(190, ImageColorSpace::Srgb)),
        normal: Some(image(128, ImageColorSpace::Linear)),
        roughness: Some(image(64, ImageColorSpace::Linear)),
        mask: Some(image(255, ImageColorSpace::Linear)),
        ..Default::default()
    };
    let mut images = MaterialImages::default();
    let desc = Material3dDescriptor::default();
    let plain = images.surface_data(&desc);
    assert_eq!(plain.flags[3] & AUTHORED_DETAIL, 0);
    assert_eq!(std::mem::offset_of!(SurfaceData, detail), 920);
    images.set_detail(DetailSnapshot::capture(&world, &layer).as_ref());
    let layout = ScalarLayout::new(&images.slots);
    assert_eq!(
        layout
            .pages
            .iter()
            .map(|p| (p.first_word, p.channels, p.wide))
            .collect::<Vec<_>>(),
        [(0, 7, true), (42, 3, false), (53, 1, false), (60, 1, false)]
    );
    assert_eq!(layout.words, 67);
    let surface = images.surface_data(&desc);
    assert_ne!(surface.flags[3] & AUTHORED_DETAIL, 0);
    assert_eq!(surface.detail.maps, 15);
    assert_eq!(surface.layer_sources[10].first_texel, 0);
    assert_eq!(surface.layer_sources[13].first_texel, 60);
    layer.mask = layer.albedo.clone();
    layer.normal_strength = 0.0;
    images.set_detail(DetailSnapshot::capture(&world, &layer).as_ref());
    assert_eq!(ScalarLayout::new(&images.slots).pages.len(), 2);
    assert_eq!(images.surface_data(&desc).detail.maps, 13);
    let missing = TextureRef::product(nara_asset::AssetProductRef::from_bytes([8; 32]).unwrap());
    for inactive in [
        DetailLayer3d {
            strength: 0.0,
            ..layer.clone()
        },
        DetailLayer3d {
            albedo_strength: 0.0,
            roughness_strength: 0.0,
            ..layer.clone()
        },
        DetailLayer3d {
            mask: Some(missing.clone()),
            ..layer.clone()
        },
        DetailLayer3d {
            albedo: Some(missing),
            mask: layer.mask,
            ..Default::default()
        },
        DetailLayer3d::default(),
    ] {
        images.set_detail(DetailSnapshot::capture(&world, &inactive).as_ref());
        assert!(ScalarLayout::new(&images.slots).pages.is_empty());
        assert_eq!(
            bytemuck::bytes_of(&plain),
            bytemuck::bytes_of(&images.surface_data(&desc))
        );
    }
}

#[test]
fn indirect_ao_flags_pack_independently_of_vertex_tint() {
    let images = MaterialImages::default();
    for (vertex, instance, bits) in [
        (false, false, 0),
        (true, false, 256),
        (false, true, 512),
        (true, true, 768),
    ] {
        let desc = Material3dDescriptor {
            vertex_alpha_as_ao: vertex,
            instance_custom_x_as_ao: instance,
            ..Default::default()
        };
        assert_eq!(images.surface_data(&desc).flags[3], bits);
        assert!(!uses_tier2_layers(&desc));
    }
}

#[test]
fn tier2_requires_height_or_an_active_pbr_layer() {
    let plain = Material3dDescriptor::default();
    assert!(!uses_tier2_layers(&plain));
    for material in [
        Material3dDescriptor {
            subsurface_radius: 1.0,
            ..plain.clone()
        },
        Material3dDescriptor {
            subsurface_factor: 1.0,
            ..plain.clone()
        },
    ] {
        assert!(!uses_tier2_layers(&material));
    }
    for mut material in [
        Material3dDescriptor {
            clearcoat_factor: 0.1,
            ..plain.clone()
        },
        Material3dDescriptor {
            sheen_color: nara_core::LinearRgb::new(0.0, 0.1, 0.0),
            ..plain.clone()
        },
        Material3dDescriptor {
            transmission_factor: 0.1,
            ..plain.clone()
        },
        Material3dDescriptor {
            subsurface_factor: 0.1,
            subsurface_radius: 1.0,
            ..plain.clone()
        },
        Material3dDescriptor {
            anisotropy_strength: 0.1,
            ..plain.clone()
        },
        Material3dDescriptor {
            height_scale: 0.1,
            ..plain
        },
    ] {
        assert!(uses_tier2_layers(&material));
        material.shading_model = ShadingModel3d::Unlit;
        assert_eq!(uses_tier2_layers(&material), material.height_scale > 0.0);
    }
}

#[test]
fn refresh_reconciles_binding_metadata_targets_and_inactive_slots() {
    let world = World::new();
    let mut map = TextureBinding3d::from(TextureRef::inline(pixel([42; 4])));
    let mut material = Material3dDescriptor {
        base_color_texture: Some(map.clone()),
        ..Default::default()
    };
    let mut images = MaterialImages::capture(&world, &material, false);
    assert_eq!(images.refresh(&world, &material, false), 0);
    map.uv_set = TextureUvSet::Uv1;
    map.uv_transform.rotation = 0.3;
    map.sampler = DetailLayer3d::TILE_SAMPLER;
    material.base_color_texture = Some(map.clone());
    assert_eq!(images.refresh(&world, &material, false), 1);
    assert!(images.slots[0].uv1);
    assert_eq!(images.slots[0].transform, map.uv_transform);
    assert_eq!(images.slots[0].sampler, map.sampler);
    for _ in 0..2 {
        let target = RenderImage2d::allocate_handle().unwrap();
        material.base_color_texture =
            Some(TextureBinding3d::from(TextureRef::render_target(target)));
        assert_eq!(images.refresh(&world, &material, false), 1);
        assert_eq!(images.slots[0].target, Some(target));
        assert!(images.slots[0].image.is_none());
    }
    material.base_color_texture = Some(map.clone());
    assert_eq!(images.refresh(&world, &material, false), 1);
    assert!(images.slots[0].target.is_none());
    material.base_color_texture = None;
    material.height_texture = Some(map);
    material.height_scale = 1.0;
    assert_eq!(images.refresh(&world, &material, false), 1 | 1 << 14);
    material.height_scale = 0.0;
    assert_eq!(images.refresh(&world, &material, false), 1 << 14);
    material.height_scale = 1.0;
    assert_eq!(images.refresh(&world, &material, false), 1 << 14);
    material.shading_model = ShadingModel3d::MToon;
    assert_eq!(images.refresh(&world, &material, false), 1 << 14);
    assert!(images.is_solid_default_samplers());
}

#[test]
fn mtoon_captures_nine_slots_and_preserves_surface_data_size() {
    use nara_asset::model::{MToonDescriptor, MToonOutlineWidthMode};
    assert_eq!(size_of::<SurfaceData>(), 960);

    let world = World::new();
    let make = |rgba: [u8; 4]| TextureBinding3d::from(TextureRef::inline(pixel(rgba)));
    let bc5_normal = ImageAsset::new(
        nara_asset::image::ImageExtent::new(4, 4),
        ImageFormat::Bc5,
        ImageColorSpace::Linear,
        vec![0; 16],
    )
    .unwrap();
    let rt_handle = RenderImage2d::allocate_handle().unwrap();
    let desc = Material3dDescriptor {
        shading_model: ShadingModel3d::MToon,
        height_scale: 0.5,
        base_color_texture: Some(TextureBinding3d::from(TextureRef::render_target(rt_handle))),
        normal_texture: Some(TextureBinding3d::from(TextureRef::inline(bc5_normal))),
        emissive_texture: Some(make([10, 20, 30, 255])),
        mtoon: Some(Box::new(MToonDescriptor {
            outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
            outline_width_factor: 0.02,
            render_queue_offset: 25,
            transparent_with_z_write: true,
            shade_color_texture: Some(make([1, 2, 3, 255])),
            matcap_texture: Some(make([4, 5, 6, 255])),
            rim_texture: Some(make([7, 8, 9, 255])),
            shading_shift_texture: Some(make([11, 12, 13, 255])),
            uv_animation_mask_texture: Some(make([14, 15, 16, 255])),
            outline_width_texture: Some(make([17, 18, 19, 255])),
            ..Default::default()
        })),
        ..Default::default()
    };
    assert!(!uses_tier2_layers(&desc));
    assert!(!uses_stock_transmission(&desc));

    let images = MaterialImages::capture(&world, &desc, false);
    assert_eq!(images.slots[0].target, Some(rt_handle));
    for (slot, bound) in images
        .slots
        .iter()
        .enumerate()
        .take(MTOON_TEXTURE_SLOTS)
        .skip(1)
    {
        assert!(bound.image.is_some(), "missing MToon slot {slot}");
    }
    for (slot, bound) in images.slots.iter().enumerate().skip(MTOON_TEXTURE_SLOTS) {
        assert!(bound.image.is_none(), "unexpected slot {slot}");
    }
    let state = images.mtoon_state(&desc).expect("MToon state");
    assert!(state.has_outline());
    assert_eq!(
        state.outline_width_mode,
        MToonOutlineWidthMode::WorldCoordinates
    );
    assert_eq!(state.outline_width_factor, 0.02);
    assert_eq!(state.render_queue_offset, 9);
    assert!(state.transparent_with_z_write);
    assert!(state.normal_two_channel);
    assert!(state.base_color_premultiplied);
}
#[test]
fn signed_zero_shares_the_detail_cache_entry() {
    use std::hash::BuildHasher;
    let world = World::new();
    let snapshot = |zero| {
        DetailSnapshot::capture(
            &world,
            &DetailLayer3d {
                albedo: Some(TextureRef::inline(pixel([255; 4]))),
                normal_strength: zero,
                roughness_strength: zero,
                ..Default::default()
            },
        )
        .unwrap()
    };
    let (a, b) = (snapshot(-0.0), snapshot(0.0));
    let hash = std::collections::hash_map::RandomState::new();
    assert!(a == b);
    assert_eq!(hash.hash_one(a), hash.hash_one(b));
}

#[test]
fn bloom_contribution_packs_into_attenuation_w_without_changing_surface_stride() {
    assert_eq!(size_of::<SurfaceData>(), 960);
    let images = MaterialImages::default();
    let default_surface = images.surface_data(&Material3dDescriptor::default());
    assert_eq!(default_surface.bloom_contribution(), 1.0);

    for (raw, expected) in [
        (0.0_f32, 0.0_f32),
        (0.25, 0.25),
        (1.0, 1.0),
        (-0.5, 0.0),
        (2.5, 1.0),
        (f32::NAN, 1.0),
        (f32::INFINITY, 1.0),
    ] {
        let surface = images.surface_data(&Material3dDescriptor {
            bloom_contribution: raw,
            ..Default::default()
        });
        assert_eq!(surface.bloom_contribution(), expected);
    }
}
