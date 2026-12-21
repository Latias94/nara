use nara_core::{Color, Vec2};
use nara_render_2d::{
    lighting::PointLight2d,
    mesh2d::{Mesh2d, Mesh2dPlugin},
};
use nara_render_core::gpu::GpuFeatureTier;
use nara_render_data::{
    DirectionalLight2d, LightBlendMode2d, LightInfluence2d, LightMaskChannel2d, LightReceiver2d,
    LightSurface2d, LightZRange2d, LocalLightOptics2d,
};
use nara_scene::spatial::{ChildOf, RenderOrder2d, Transform};

use super::{HdrFrame, PIXEL_CENTER, Probe, TOLERANCE, assert_pixel, finish, rectangle, scene};
use crate::normal_map_lighting::image_asset;

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn receiver_masks_and_inclusive_final_mesh_painter_z_filter_lights() {
    let (mut app, image, _) = scene(Color::rgb(0.04, 0.04, 0.04));
    app.add_plugins(Mesh2dPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let geometry = nara_asset::add_asset(world, super::materials::quad(false)).unwrap();
    let parent = world
        .spawn(RenderOrder2d {
            sub_order: 1.25,
            ..Default::default()
        })
        .id();
    let mesh = world
        .spawn((
            Mesh2d::new(geometry).with_z_order(0.25),
            LightReceiver2d {
                light_mask: 0b0010,
                ..Default::default()
            },
            Transform::from_xyz(PIXEL_CENTER.x, PIXEL_CENTER.y, 480.0),
            ChildOf(parent),
            RenderOrder2d {
                sub_order: 0.5,
                ..Default::default()
            },
        ))
        .id();
    let light = world
        .spawn((
            DirectionalLight2d {
                intensity: 0.4,
                casts_shadows: false,
                ..Default::default()
            },
            LightInfluence2d {
                light_mask: 0b0010,
                z_range: Some(LightZRange2d { min: 2.0, max: 2.0 }),
                ..Default::default()
            },
        ))
        .id();
    let mut probe = Probe::new(app, image);
    let lit = [0.44, 0.44, 0.44, 1.0];
    let dark = [0.04, 0.04, 0.04, 1.0];
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        lit,
        TOLERANCE,
        "inclusive equal bounds",
    );

    for (z, expected) in [(0.499, dark), (0.501, dark), (0.5, lit)] {
        probe.edit(|world| world.get_mut::<RenderOrder2d>(mesh).unwrap().sub_order = z);
        assert_pixel(
            HdrFrame::read(&mut probe).at(PIXEL_CENTER),
            expected,
            TOLERANCE,
            "mesh z_order participates",
        );
    }
    for (mask, expected) in [(0b0001, dark), (0b0110, lit), (0, dark)] {
        probe.edit(|world| world.get_mut::<LightReceiver2d>(mesh).unwrap().light_mask = mask);
        assert_pixel(
            HdrFrame::read(&mut probe).at(PIXEL_CENTER),
            expected,
            TOLERANCE,
            "receive mask intersection",
        );
    }
    probe.edit(|world| {
        world.get_mut::<LightReceiver2d>(mesh).unwrap().light_mask = 0b0010;
        world.get_mut::<LightInfluence2d>(light).unwrap().z_range =
            Some(LightZRange2d { min: 1.0, max: 2.0 });
    });
    for (z, expected) in [(-0.5, lit), (0.5, lit), (-0.501, dark), (0.501, dark)] {
        probe.edit(|world| world.get_mut::<RenderOrder2d>(mesh).unwrap().sub_order = z);
        assert_pixel(
            HdrFrame::read(&mut probe).at(PIXEL_CENTER),
            expected,
            TOLERANCE,
            "both inclusive endpoints",
        );
    }
    probe.edit(|world| {
        world.despawn(mesh);
        let sprite = rectangle(world, PIXEL_CENTER, Vec2::splat(2.0), Color::WHITE);
        world.entity_mut(sprite).insert((
            ChildOf(parent),
            Transform::from_xyz(PIXEL_CENTER.x, PIXEL_CENTER.y, -480.0),
            RenderOrder2d {
                sub_order: 0.75,
                ..Default::default()
            },
            LightReceiver2d {
                light_mask: 0b0010,
                ..Default::default()
            },
        ));
        world.get_mut::<LightInfluence2d>(light).unwrap().z_range =
            Some(LightZRange2d { min: 2.0, max: 2.0 });
    });
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        lit,
        TOLERANCE,
        "sprite depth inherits the parent through the same range filter",
    );
    finish(probe);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn ordered_blends_merge_local_and_directional_lights_with_entity_ties() {
    ordered_blends(None);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn forced_no_compute_preserves_ordered_analytical_blends() {
    ordered_blends(Some(GpuFeatureTier::DownlevelNoCompute));
}

fn ordered_blends(tier: Option<GpuFeatureTier>) {
    let (mut app, image, _) = scene(Color::rgb(0.2, 0.2, 0.2));
    let world = app.world_mut().unwrap();
    let receiver = rectangle(world, PIXEL_CENTER, Vec2::splat(2.0), Color::WHITE);
    world
        .entity_mut(receiver)
        .insert(LightReceiver2d::default());
    world.spawn((
        DirectionalLight2d {
            color: Color::rgb(1.0, 0.0, 0.0),
            intensity: 0.4,
            casts_shadows: false,
            ..Default::default()
        },
        LightInfluence2d {
            order: -10,
            ..Default::default()
        },
    ));
    let subtract = world
        .spawn((
            PointLight2d {
                color: Color::rgb(1.0, 0.0, 0.0),
                intensity: 0.3,
                radius: 8.0,
            },
            LightInfluence2d {
                order: 0,
                blend_mode: LightBlendMode2d::Subtract,
                ..Default::default()
            },
            Transform::from_translation(PIXEL_CENTER.extend(0.0)),
        ))
        .id();
    let mix = world
        .spawn((
            DirectionalLight2d {
                color: Color::rgb(0.0, 0.0, 0.8),
                intensity: 1.0,
                casts_shadows: false,
                ..Default::default()
            },
            LightInfluence2d {
                order: 10,
                blend_mode: LightBlendMode2d::Mix,
                mix_weight: 0.5,
                ..Default::default()
            },
        ))
        .id();
    let mut probe = Probe::with_tier(app, image, tier);
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        [0.15, 0.1, 0.5, 1.0],
        TOLERANCE,
        "Add then local Subtract then directional Mix",
    );
    probe.edit(|world| world.get_mut::<LightInfluence2d>(subtract).unwrap().order = 20);
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        [0.0, 0.1, 0.5, 1.0],
        TOLERANCE,
        "subtract after mix",
    );
    probe.edit(|world| world.get_mut::<LightInfluence2d>(subtract).unwrap().order = -20);
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        [0.15, 0.1, 0.5, 1.0],
        TOLERANCE,
        "negative intermediate light survives until the final clamp",
    );
    probe.edit(|world| {
        world.get_mut::<LightInfluence2d>(subtract).unwrap().order = 0;
        world.get_mut::<LightInfluence2d>(mix).unwrap().order = 0;
    });
    let expected = if subtract.to_bits() < mix.to_bits() {
        [0.15, 0.1, 0.5, 1.0]
    } else {
        [0.0, 0.1, 0.5, 1.0]
    };
    let tied = HdrFrame::read(&mut probe);
    assert_pixel(
        tied.at(PIXEL_CENTER),
        expected,
        TOLERANCE,
        "equal orders use entity ID, not light kind",
    );
    for _ in 0..3 {
        assert_pixel(
            HdrFrame::read(&mut probe).at(PIXEL_CENTER),
            expected,
            0.001,
            "stable repeated ordering",
        );
    }
    finish(probe);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn cookie_linear_rgb_alpha_missing_outside_and_custom_falloff() {
    cookies(None);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn forced_no_compute_preserves_cookie_and_surface_mask_sampling() {
    cookies(Some(GpuFeatureTier::DownlevelNoCompute));
}

fn cookies(tier: Option<GpuFeatureTier>) {
    let (mut app, image, _) = scene(Color::BLACK);
    let world = app.world_mut().unwrap();
    let receiver = rectangle(world, PIXEL_CENTER, Vec2::splat(2.0), Color::WHITE);
    world
        .entity_mut(receiver)
        .insert(LightReceiver2d::default());
    let cookie = image_asset(world, 1, 1, [[128, 255, 64, 128]]);
    let mask = image_asset(world, 1, 1, [[64, 128, 192, 224]]);
    let pending =
        nara_asset::allocate_anonymous_handle::<nara_render_core::image::ImageAsset>().unwrap();
    let light = world
        .spawn((
            PointLight2d {
                color: Color::WHITE,
                intensity: 0.8,
                radius: 8.0,
            },
            LightInfluence2d::default(),
            LocalLightOptics2d {
                cookie: Some(cookie.into()),
                ..Default::default()
            },
            Transform::from_translation(PIXEL_CENTER.extend(0.0)),
        ))
        .id();
    let mut probe = Probe::with_tier(app, image, tier);
    let expected = [
        0.8 * 128.0 / 255.0 * 128.0 / 255.0,
        0.8 * 128.0 / 255.0,
        0.8 * 64.0 / 255.0 * 128.0 / 255.0,
        1.0,
    ];
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        expected,
        TOLERANCE,
        "linear cookie RGB and alpha exactly once",
    );
    probe.edit(|world| {
        world
            .get_mut::<LocalLightOptics2d>(light)
            .unwrap()
            .cookie_uv_offset = Vec2::new(1.5, 0.0)
    });
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        [0.0, 0.0, 0.0, 1.0],
        TOLERANCE,
        "outside authored cookie rect is black",
    );
    probe.edit(|world| {
        let mut optics = world.get_mut::<LocalLightOptics2d>(light).unwrap();
        optics.cookie_uv_offset = Vec2::ZERO;
        optics.cookie = Some(pending.into());
    });
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        [0.8, 0.8, 0.8, 1.0],
        TOLERANCE,
        "pending cookie is white",
    );
    probe.edit(|world| world.get_mut::<LocalLightOptics2d>(light).unwrap().cookie = None);
    assert_pixel(
        HdrFrame::read(&mut probe).at(PIXEL_CENTER),
        [0.8, 0.8, 0.8, 1.0],
        TOLERANCE,
        "absent cookie is white",
    );
    for (channel, value) in [
        (LightMaskChannel2d::None, 1.0),
        (LightMaskChannel2d::R, 64.0 / 255.0),
        (LightMaskChannel2d::G, 128.0 / 255.0),
        (LightMaskChannel2d::B, 192.0 / 255.0),
        (LightMaskChannel2d::A, 224.0 / 255.0),
    ] {
        probe.edit(|world| {
            world.entity_mut(receiver).insert(LightSurface2d {
                mask_map: Some(mask.into()),
                ..Default::default()
            });
            world
                .get_mut::<LightInfluence2d>(light)
                .unwrap()
                .mask_channel = channel;
        });
        assert_pixel(
            HdrFrame::read(&mut probe).at(PIXEL_CENTER),
            [0.8 * value, 0.8 * value, 0.8 * value, 1.0],
            TOLERANCE,
            "surface mask channel",
        );
    }
    probe.edit(|world| {
        world
            .get_mut::<LightInfluence2d>(light)
            .unwrap()
            .mask_channel = LightMaskChannel2d::None;
        world
            .get_mut::<Transform>(light)
            .unwrap()
            .set_xy(PIXEL_CENTER - Vec2::X * 2.0);
    });
    for exponent in [0.25, 1.0, 2.0, 4.0, 16.0] {
        probe.edit(|world| {
            world
                .get_mut::<LocalLightOptics2d>(light)
                .unwrap()
                .falloff_exponent = exponent
        });
        let expected = 0.8 * 0.75_f32.powf(exponent);
        assert_pixel(
            HdrFrame::read(&mut probe).at(PIXEL_CENTER),
            [expected, expected, expected, 1.0],
            TOLERANCE,
            "authored falloff exponent",
        );
    }
    finish(probe);
}
