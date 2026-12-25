use nara_asset::{
    AssetProductRef, allocate_anonymous_handle,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFlags, ImageFormat},
};
use nara_core::{Color, Quat, Vec2, Vec3};
use nara_reflect::{ComponentValue, Schema};
use nara_render_data::RenderLayers;
use nara_render_data_3d::{
    AreaLight3d, CookieAtlasLayout, CookieAtlasLimits, CookieAtlasRegion, CookiePixels,
    GtaoSettings, LightCookie3d, builtin_render_data_3d_schemas,
};
use nara_scene::spatial::{GlobalTransform, Transform};

fn image(extent: ImageExtent, color_space: ImageColorSpace, texel: [u8; 4]) -> ImageAsset {
    ImageAsset::new(
        extent,
        ImageFormat::Rgba8,
        color_space,
        texel.repeat(extent.pixel_count() as usize),
    )
    .unwrap()
}

#[test]
fn gtao_enabled_defaults_for_omitted_authoring_field_and_round_trips() {
    let active = GtaoSettings::default();
    assert!(active.is_active());
    let disabled = GtaoSettings {
        enabled: false,
        ..active
    };
    assert!(!disabled.is_active());
    assert_eq!(
        GtaoSettings::decode_postcard(&disabled.encode_postcard().unwrap()).unwrap(),
        disabled
    );
    let ComponentValue::Map(mut fields) = disabled.encode_component().unwrap() else {
        panic!("expected structured GTAO settings");
    };
    fields.remove("enabled");
    assert_eq!(
        GtaoSettings::decode_component((&ComponentValue::Map(fields)).into()).unwrap(),
        active
    );
}

#[test]
fn schemas_round_trip_authoring_and_skip_runtime_image_sources() {
    let catalog = builtin_render_data_3d_schemas().unwrap();
    assert!(catalog.contains(&LightCookie3d::type_schema().unwrap()));
    let area_schema = AreaLight3d::type_schema().unwrap();
    assert!(catalog.contains(&area_schema));
    assert_eq!(
        area_schema
            .fields()
            .iter()
            .map(|field| field.id().as_str())
            .collect::<Vec<_>>(),
        [
            "color",
            "intensity",
            "range",
            "width",
            "height",
            "two_sided",
            "visible",
            "layers"
        ]
    );
    let defaults = area_schema
        .with_defaults(ComponentValue::Map(Default::default()))
        .unwrap();
    let default_area = AreaLight3d::decode_component((&defaults).into()).unwrap();
    assert_eq!(
        (
            default_area.width,
            default_area.height,
            default_area.visible
        ),
        (1.0, 1.0, true)
    );

    let cookie = LightCookie3d {
        texture: Some(AssetProductRef::from_bytes([9; 32]).unwrap().into()),
        directional_tile_size: Vec2::new(2.0, 3.0),
        uv_scale: Vec2::new(-1.0, 0.5),
        uv_offset: Vec2::new(0.25, -0.125),
        intensity: 0.75,
    };
    let encoded = cookie.encode_component().unwrap();
    assert_eq!(
        LightCookie3d::decode_component((&encoded).into()).unwrap(),
        cookie
    );
    for texture in [
        nara_asset::AssetSlot::handle(allocate_anonymous_handle().unwrap()),
        nara_asset::AssetSlot::inline(image(
            ImageExtent::new(1, 1),
            ImageColorSpace::Linear,
            [255; 4],
        )),
    ] {
        assert!(
            LightCookie3d {
                texture: Some(texture),
                ..cookie.clone()
            }
            .encode_component()
            .is_err()
        );
    }

    let area = AreaLight3d {
        color: Color::rgb(1.0, 0.5, 0.25),
        intensity: 4.0,
        range: 3.0,
        width: 4.0,
        height: 2.0,
        two_sided: true,
        visible: false,
        layers: RenderLayers::layer(2),
    };
    let encoded = area.encode_component().unwrap();
    assert_eq!(
        AreaLight3d::decode_component((&encoded).into()).unwrap(),
        area
    );
}

#[test]
fn invalid_authored_parameters_and_degenerate_emitters_are_rejected() {
    for size in [
        Vec2::ZERO,
        Vec2::splat(f32::NAN),
        Vec2::splat(f32::from_bits(1)),
    ] {
        let cookie = LightCookie3d {
            directional_tile_size: size,
            ..Default::default()
        };
        assert!(cookie.directional_tile_inverse().is_none());
        assert!(cookie.encode_component().is_err());
    }
    let cookie = LightCookie3d {
        intensity: 1.5,
        ..Default::default()
    };
    assert!(cookie.encode_component().is_err());
    let cookie = LightCookie3d {
        uv_offset: Vec2::splat(f32::INFINITY),
        ..Default::default()
    };
    assert!(cookie.encode_component().is_err());

    for area in [
        AreaLight3d {
            width: 0.0,
            ..Default::default()
        },
        AreaLight3d {
            height: 0.0,
            ..Default::default()
        },
    ] {
        assert!(area.encode_component().is_err());
        assert!(area.world_rect(&GlobalTransform::IDENTITY).is_none());
    }
    let degenerate = GlobalTransform::from_transform(Transform {
        scale: Vec3::new(0.0, 1.0, 1.0),
        ..Default::default()
    });
    assert!(AreaLight3d::default().world_rect(&degenerate).is_none());
    assert!(LightCookie3d::projector_axes(&degenerate).is_none());
}

#[test]
fn rectangle_bounds_enclose_world_space_corners_with_range() {
    let rotation = Quat::from_rotation_y(0.7);
    let transform = GlobalTransform::from_transform(Transform {
        translation: Vec3::new(2.0, 3.0, 4.0),
        rotation,
        scale: Vec3::new(-2.0, 0.5, 1.0),
    });
    let area = AreaLight3d {
        width: 2.0,
        height: 4.0,
        range: 3.0,
        ..Default::default()
    };
    let rect = area.world_rect(&transform).unwrap();
    assert_eq!(rect.center, transform.translation());
    assert!(rect.right.abs_diff_eq(rotation * Vec3::NEG_X * 2.0, 1.0e-6));
    assert!(rect.up.abs_diff_eq(Vec3::Y, 1.0e-6));
    assert!(rect.normal.abs_diff_eq(rotation * Vec3::NEG_Z, 1.0e-6));
    assert!((rect.quarter_area - 2.0).abs() < 1.0e-6);
    assert!(rect.cluster_radius >= area.range + (rect.right + rect.up).length());
}

#[test]
fn shelf_packing_reserves_baked_layers_and_skips_oversized_images() {
    let extent = ImageExtent::new(2, 2);
    let first = image(extent, ImageColorSpace::Linear, [1; 4]).content_hash();
    let second = image(extent, ImageColorSpace::Linear, [2; 4]).content_hash();
    let oversized = image(extent, ImageColorSpace::Linear, [3; 4]).content_hash();
    let images = [
        (first, extent),
        (second, extent),
        (oversized, ImageExtent::new(5, 4)),
    ];
    let limits = CookieAtlasLimits {
        max_dimension: 4,
        max_layers: 2,
        max_texels: 24,
    };
    let mut layout = CookieAtlasLayout::default();
    layout.pack(images.into_iter(), extent, 1, limits);
    assert_eq!(layout.extent, ImageExtent::new(4, 3));
    assert_eq!(layout.layers, 1);
    assert_eq!(
        layout.regions,
        [
            (
                first,
                CookieAtlasRegion {
                    layer: 0,
                    rect: [0, 0, 2, 2]
                }
            ),
            (
                second,
                CookieAtlasRegion {
                    layer: 0,
                    rect: [2, 0, 2, 2]
                }
            ),
        ]
    );
    assert_eq!(layout.regions[0].1.mip_rect(1), Some([0, 2, 1, 1]));
    assert_eq!(layout.regions[1].1.mip_rect(1), Some([2, 2, 1, 1]));
    assert_eq!(layout.regions[0].1.mip_rect(2), None);
    layout.pack(images.into_iter(), extent, 2, limits);
    assert_eq!(layout.extent, extent);
    assert_eq!(layout.layers, 0);
    assert!(layout.regions.is_empty());
}

#[test]
fn cookie_mips_average_linear_rgb_and_include_odd_edges() {
    let source = ImageAsset::new(
        ImageExtent::new(5, 3),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        (0..15)
            .flat_map(|i| [if i % 5 == 4 { 255 } else { 0 }, 255, 0, 0])
            .collect(),
    )
    .unwrap();
    let mut mips = Vec::new();
    CookiePixels::new(&source)
        .unwrap()
        .visit_mips(|level, pixels| {
            assert_eq!(mips.len(), level as usize);
            mips.push(pixels.collect::<Vec<_>>());
        });
    assert_eq!(mips.iter().map(Vec::len).collect::<Vec<_>>(), [15, 2, 1]);
    assert_eq!(
        mips[1],
        [[0, 0x3c00, 0, 0x3c00], [0x3666, 0x3c00, 0, 0x3c00]]
    );
    assert_eq!(mips[2], [[0x3266, 0x3c00, 0, 0x3c00]]);
}

#[test]
fn atlas_conversion_uses_linear_rgb_and_rejects_non_color_inputs() {
    let extent = ImageExtent::new(2, 2);
    let linear = image(extent, ImageColorSpace::Linear, [128, 0, 255, 0]);
    let srgb = image(extent, ImageColorSpace::Srgb, [128, 0, 255, 0]);
    let linear_pixels: Vec<_> = CookiePixels::new(&linear).unwrap().rows(1..2).collect();
    let srgb_pixels: Vec<_> = CookiePixels::new(&srgb).unwrap().rows(1..2).collect();
    assert_eq!(linear_pixels, [[0x3804, 0, 0x3c00, 0x3c00]; 2]);
    assert_eq!(srgb_pixels, [[0x32e8, 0, 0x3c00, 0x3c00]; 2]);
    assert!(CookiePixels::new(&linear.with_flags(ImageFlags::NORMAL_MAP)).is_none());
    let compressed = ImageAsset::new(
        ImageExtent::new(4, 4),
        ImageFormat::Bc7,
        ImageColorSpace::Srgb,
        vec![0; 16],
    )
    .unwrap();
    assert!(CookiePixels::new(&compressed).is_none());
}

#[cfg(feature = "runtime")]
#[test]
fn cookie_resolution_follows_asset_replacement_and_runtime_source_precedence() {
    use nara_asset::{AssetServer, Assets};
    use nara_ecs::World;

    let product = AssetProductRef::from_bytes([12; 32]).unwrap();
    let mut world = World::new();
    let mut server = AssetServer::new();
    let handle = server.reserve_product::<ImageAsset>(product).unwrap();
    world.insert_resource(server);
    let mut cookie = LightCookie3d::from_asset(product);
    assert!(cookie.resolve(&world).is_none());

    let first = image(
        ImageExtent::new(1, 1),
        ImageColorSpace::Linear,
        [255, 0, 0, 255],
    );
    let replacement = image(
        ImageExtent::new(1, 1),
        ImageColorSpace::Linear,
        [0, 255, 0, 255],
    );
    let mut assets = Assets::default();
    assets.insert(handle, first.clone());
    world.insert_resource(assets);
    assert_eq!(cookie.resolve(&world), Some(&first));
    assert_eq!(
        LightCookie3d::from_handle(handle).resolve(&world),
        Some(&first)
    );
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(handle, replacement.clone());
    assert_eq!(cookie.resolve(&world), Some(&replacement));
    assert_eq!(
        LightCookie3d::from_handle(handle).resolve(&world),
        Some(&replacement)
    );
    cookie.texture = Some(first.clone().into());
    assert_eq!(cookie.resolve(&world), Some(&first));
    cookie.intensity = 0.0;
    assert!(cookie.resolve(&world).is_none());
}
