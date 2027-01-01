use std::f32::consts::{FRAC_1_SQRT_2, FRAC_PI_3, FRAC_PI_6};

use nara_asset::image::{ImageColorSpace, ImageExtent};
use nara_scene::spatial::Transform;

use super::*;
use crate::local_shadows::{LocalShadows, MAX_TILES, POINT_FACE_COUNT};

#[test]
fn incompatible_cookie_records_one_warning_per_live_entity_in_each_world() {
    let image = ImageAsset::new(
        ImageExtent::new(4, 4),
        ImageFormat::Bc7,
        ImageColorSpace::Linear,
        vec![0; 16],
    )
    .unwrap();
    let [(mut a, light_a), (mut b, light_b)] = [(); 2].map(|()| {
        let mut world = World::new();
        world.init_resource::<CookieWarnings>();
        let light = world
            .spawn((
                DirectionalLight::default(),
                LightCookie3d::from_image(image.clone()),
            ))
            .id();
        (world, light)
    });
    let mut lights = SceneLights::default();
    for world in [&a, &b, &a, &b] {
        lights.capture(world, ShadowConfig3d::default(), |_| {}, |_, _| [0; 4]);
        assert_eq!(lights.directional.len(), 1);
        assert!(lights.directional[0].cookie.is_none());
    }
    let warned = |world: &World| world.resource::<CookieWarnings>().0.lock().unwrap().clone();
    assert!(warned(&a).contains(&light_a));
    assert!(warned(&b).contains(&light_b));
    a.despawn(light_a);
    lights.capture(&a, ShadowConfig3d::default(), |_| {}, |_, _| [0; 4]);
    assert!(warned(&a).is_empty());
    assert!(warned(&b).contains(&light_b));
    b.despawn(light_b);
    lights.capture(&b, ShadowConfig3d::default(), |_| {}, |_, _| [0; 4]);
    assert!(warned(&b).is_empty());
}

#[test]
fn layer_masks_select_ambient_directional_and_local_lights_with_per_light_bias() {
    let mut world = World::new();
    let other = RenderLayers::layer(4);
    world.spawn((
        AmbientLight {
            intensity: 2.0,
            ..Default::default()
        },
        other,
    ));
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
        other,
    ));
    world.spawn(PointLight::default());
    world.spawn((
        SpotLight::default(),
        other,
        ShadowBias3d {
            depth_bias: Some(2.0),
            softness: Some(0.0),
            ..Default::default()
        },
    ));
    let config = ShadowConfig3d {
        normal_bias: 1.5,
        ..Default::default()
    };
    let mut lights = SceneLights::default();
    lights.capture(&world, config, |_| {}, |_, _| [0; 4]);
    let default = lights.for_layers(RenderLayers::DEFAULT);
    assert_eq!((default.directional_count, default.sun_shadow), (0, None));
    assert_eq!(
        default
            .data
            .iter()
            .map(|light| light.kind)
            .collect::<Vec<_>>(),
        [LightData::POINT]
    );
    assert_eq!(default.ambient, Vec3::ZERO);

    let other = lights.for_layers(other);
    assert_eq!((other.directional_count, other.sun_shadow), (1, Some(0)));
    assert_eq!(other.data[0].kind, LightData::DIRECTIONAL);
    assert_eq!(other.data[1].kind, LightData::SPOT);
    assert_eq!(other.data[1].shadow_filter, [2.0, 1.5, 0.0, 0.0]);
    assert_eq!(other.ambient, Vec3::splat(2.0));
    assert!(lights.for_layers(RenderLayers::NONE).data.is_empty());
}

#[test]
fn local_lights_with_unrepresentable_shadows_keep_their_radiance() {
    let mut world = World::new();
    for outer_angle in [0.0, FRAC_PI_2] {
        world.spawn(SpotLight {
            inner_angle: 0.0,
            outer_angle,
            shadows_enabled: true,
            ..Default::default()
        });
    }
    for range in [f32::MIN_POSITIVE, 10.0] {
        world.spawn(PointLight {
            range,
            shadows_enabled: true,
            ..Default::default()
        });
    }
    let config = ShadowConfig3d::default();
    let mut lights = SceneLights::default();
    lights.capture(&world, config, |_| {}, |_, _| [0; 4]);
    let lights = lights.for_layers(RenderLayers::DEFAULT);
    assert_eq!(lights.data.len(), 4);
    assert!(lights.data.iter().all(|light| light.radiance == [1.0; 3]));
    let shadows = LocalShadows::new(
        &lights,
        Vec3::ZERO,
        Vec3::ZERO,
        &nara_scene::spatial::Frustum::from_clip_matrix(nara_core::Mat4::from_scale(Vec3::splat(
            0.001,
        )))
        .unwrap(),
        config,
        4096,
    )
    .unwrap();
    assert_eq!(shadows.matrices.len(), POINT_FACE_COUNT as usize);
    // Entity bits, including generation, determine the upload order across light kinds.
    assert!(
        lights
            .local_shadow_candidates
            .windows(2)
            .all(|pair| pair[0].1.to_bits() < pair[1].1.to_bits())
    );
    assert_eq!(shadows.light_tiles, [(0, 1)]);
    assert_eq!(lights.data[0].kind, LightData::POINT);
    assert_eq!(lights.data[0].position_range[3], 10.0);
}

#[test]
fn shadow_atlas_admits_the_most_important_lights_within_the_tile_budget() {
    let mut world = World::new();
    for x in 0..70 {
        let transform =
            GlobalTransform::from_transform(Transform::from_translation(Vec3::X * x as f32));
        world.spawn((
            SpotLight {
                shadows_enabled: true,
                ..Default::default()
            },
            transform,
        ));
    }
    let default = ShadowConfig3d::default();
    let mut lights = SceneLights::default();
    lights.capture(&world, default, |_| {}, |_, _| [0; 4]);
    let lights = lights.for_layers(RenderLayers::DEFAULT);
    let plan = LocalShadows::new(
        &lights,
        Vec3::ZERO,
        Vec3::ZERO,
        &nara_scene::spatial::Frustum::from_clip_matrix(nara_core::Mat4::from_scale(Vec3::splat(
            0.001,
        )))
        .unwrap(),
        default,
        4096,
    )
    .unwrap();
    assert_eq!(plan.matrices.len(), MAX_TILES as usize);
    assert!(
        plan.light_tiles
            .iter()
            .all(|&(index, _)| lights.data[index].position_range[0] < 64.0)
    );
    assert_eq!(lights.data.len(), 70);

    let small = ShadowConfig3d {
        local_shadow_budget: 3,
        local_shadow_resolution: 256,
        ..default
    };
    let plan = LocalShadows::new(
        &lights,
        Vec3::X * 69.0,
        Vec3::ZERO,
        &nara_scene::spatial::Frustum::from_clip_matrix(nara_core::Mat4::from_scale(Vec3::splat(
            0.001,
        )))
        .unwrap(),
        small,
        512,
    )
    .unwrap();
    let mut selected: Vec<_> = plan
        .light_tiles
        .iter()
        .map(|&(index, _)| lights.data[index].position_range[0] as u32)
        .collect();
    selected.sort_unstable();
    assert_eq!(selected, [67, 68, 69]);
    assert_eq!(plan.layout.tile(0).physical_width, 256);
}

#[test]
fn spot_cluster_bounds_enclose_the_spherical_sector_tightly() {
    let position = Vec3::new(3.0, -4.0, 2.0);
    let direction = Vec3::new(0.6, 0.8, 0.0);
    let range = 10.0;
    let sqrt_3 = 3.0_f32.sqrt();
    for (angle, offset, radius) in [
        (0.0, 0.5, 0.5),
        (FRAC_PI_6, 1.0 / sqrt_3, 1.0 / sqrt_3),
        (FRAC_PI_4, FRAC_1_SQRT_2, FRAC_1_SQRT_2),
        (FRAC_PI_3, 0.5, sqrt_3 * 0.5),
        (FRAC_PI_2, 0.0, 1.0),
    ] {
        let light = LightData {
            position_range: position.extend(range).to_array(),
            direction_outer: direction.extend(angle.cos()).to_array(),
            kind: LightData::SPOT,
            shadow_outer_angle: angle,
            ..LightData::zeroed()
        };
        let (center, actual_radius) = light.sphere();
        assert!(center.abs_diff_eq(position + direction * (range * offset), 1.0e-5));
        assert!((actual_radius - range * radius).abs() < 1.0e-5);
        let rim = position + (direction * angle.cos() + Vec3::Z * angle.sin()) * range;
        for point in [position, position + direction * range, rim] {
            assert!(point.distance(center) <= actual_radius + 1.0e-5);
        }
        let point = LightData {
            kind: LightData::POINT,
            ..light
        };
        assert_eq!(point.sphere(), (position, range));
    }
}

#[test]
fn offscreen_lights_cannot_displace_visible_shadow_tiles() {
    let mut world = World::new();
    for x in [10., 0.] {
        let transform = GlobalTransform::from_transform(Transform::from_translation(Vec3::X * x));
        world.spawn((
            PointLight {
                range: 1.,
                shadows_enabled: true,
                ..Default::default()
            },
            transform,
        ));
        world.spawn((
            SpotLight {
                range: 1.,
                shadows_enabled: true,
                ..Default::default()
            },
            transform,
        ));
    }
    let config = ShadowConfig3d {
        local_shadow_budget: 7,
        ..Default::default()
    };
    let mut lights = SceneLights::default();
    lights.capture(&world, config, |_| {}, |_, _| [0; 4]);
    let lights = lights.for_layers(RenderLayers::DEFAULT);
    let frustum =
        nara_scene::spatial::Frustum::from_clip_matrix(nara_core::Mat4::IDENTITY).unwrap();
    let plan =
        LocalShadows::new(&lights, Vec3::X * 10., Vec3::ZERO, &frustum, config, 4096).unwrap();
    assert_eq!(plan.matrices.len(), 7);
    assert!(
        plan.light_tiles
            .iter()
            .all(|&(index, _)| lights.data[index].position_range[0] == 0.)
    );
}

#[test]
fn local_atlas_keeps_point_faces_across_quality_tiers_and_device_limits() {
    let frustum =
        nara_scene::spatial::Frustum::from_clip_matrix(nara_core::Mat4::IDENTITY).unwrap();
    for count in [1, 4, 10] {
        let mut world = World::new();
        for _ in 0..count {
            world.spawn(PointLight {
                shadows_enabled: true,
                ..Default::default()
            });
        }
        let mut lights = SceneLights::default();
        lights.capture(&world, ShadowConfig3d::default(), |_| {}, |_, _| [0; 4]);
        let lights = lights.for_layers(RenderLayers::DEFAULT);
        let plan = |config, limit| {
            LocalShadows::new(&lights, Vec3::ZERO, Vec3::ZERO, &frustum, config, limit)
        };
        for limit in [4096, 8192] {
            assert!(
                plan(
                    ShadowConfig3d::default().with_local_shadow_resolution(0),
                    limit
                )
                .is_none()
            );
            let mut last = 0;
            for tier in nara_render_data::RenderQualityTier::ALL {
                let config = ShadowConfig3d::default()
                    .with_local_shadow_resolution(limit / 3)
                    .with_quality_tier(tier);
                let atlas = plan(config, limit).unwrap();
                let tiles = count * POINT_FACE_COUNT;
                assert_eq!(atlas.matrices.len(), tiles as usize);
                assert_eq!(atlas.light_tiles.len(), count as usize);
                let side = atlas.layout.tile(0).physical_width;
                assert!(side >= last && side <= config.local_shadow_resolution);
                last = side;
                for i in 0..tiles {
                    let tile = atlas.layout.tile(i);
                    assert!(tile.physical_x + side <= limit && tile.physical_y + side <= limit);
                }
            }
        }
        assert!(plan(ShadowConfig3d::default(), 23).is_none());
        assert_eq!(
            plan(ShadowConfig3d::default(), 24).unwrap().matrices.len(),
            6
        );
    }
}

#[test]
fn cookie_callbacks_can_reenter_capture_without_holding_warning_lock() {
    use std::cell::Cell;
    let mut world = World::new();
    world.init_resource::<CookieWarnings>();
    let image = ImageAsset::new(
        ImageExtent::new(4, 4),
        ImageFormat::Bc7,
        ImageColorSpace::Linear,
        vec![0; 16],
    )
    .unwrap();
    world.spawn((
        DirectionalLight::default(),
        EntityIdentity("0193a100-1111-7000-8000-000000000001".parse().unwrap()),
        LightCookie3d::from_image(image),
    ));
    let warnings = &world.resource::<CookieWarnings>().0;
    let reports = Cell::new(0);
    let keys = Cell::new(0);
    let config = ShadowConfig3d::default();
    SceneLights::default().capture(
        &world,
        config,
        |_| {
            assert!(warnings.try_lock().is_ok());
            reports.set(reports.get() + 1);
            SceneLights::default().capture(
                &world,
                config,
                |_| panic!("duplicate cookie warning"),
                |_, _| [0; 4],
            );
        },
        |_, _| {
            assert!(warnings.try_lock().is_ok());
            keys.set(keys.get() + 1);
            [0; 4]
        },
    );
    assert_eq!((keys.get(), reports.get()), (1, 1));
}

#[test]
fn cookie_updates_skip_missing_upload_rows() {
    let mut world = World::new();
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; 4],
    )
    .unwrap();
    world.spawn((
        DirectionalLight::default(),
        LightCookie3d::from_image(image),
    ));
    let mut lights = SceneLights::default();
    lights.capture(&world, ShadowConfig3d::default(), |_| {}, |_, _| [0; 4]);
    let view = lights.for_layers(RenderLayers::DEFAULT);
    assert_eq!(view.cookies.len(), 1);
    view.apply_cookies(&mut [], |_| {
        panic!("out-of-range rows must skip atlas lookup")
    });
}

#[test]
fn local_shadows_admits_small_light_at_one_thousand_kilometers() {
    let origin = Vec3::new(1_000_000.0, 250_000.0, -500_000.0);
    let mut world = World::new();
    world.spawn((
        PointLight {
            range: 2.0,
            shadows_enabled: true,
            ..Default::default()
        },
        GlobalTransform::from_transform(Transform::from_translation(
            origin + Vec3::new(0.0, 0.0, -3.0),
        )),
    ));
    let mut lights = SceneLights::default();
    lights.capture(&world, ShadowConfig3d::default(), |_| {}, |_, _| [0; 4]);
    let view = lights.for_layers(RenderLayers::DEFAULT);
    let viewport =
        nara_core::ViewportRect::from_extent(nara_core::Extent2d::new(64, 64).unwrap()).unwrap();
    let proj = nara_render_data::CameraProjection::Perspective {
        fov_y: 60.0_f32.to_radians(),
        near: 0.05,
        far: None,
    }
    .projection_matrix(viewport)
    .unwrap();
    let relative_frustum = nara_scene::spatial::Frustum::from_clip_matrix(proj).unwrap();
    let plan = LocalShadows::new(
        &view,
        origin,
        origin,
        &relative_frustum,
        ShadowConfig3d::default(),
        4096,
    )
    .unwrap();
    assert_eq!(plan.light_tiles, [(0, 1)]);
}
