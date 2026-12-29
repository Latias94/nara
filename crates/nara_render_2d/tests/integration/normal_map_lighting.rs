#[cfg(feature = "shader-reflect")]
use std::collections::BTreeMap;
use std::{f32::consts::FRAC_PI_2, time::Duration};

use nara_app::{App, RuntimeInstance};
use nara_asset::{
    AssetEvents, AssetPlugin, AssetStates, Assets, Handle, RuntimeAssetSource, SegmentBudgetConfig,
    SegmentError, SegmentGet, SegmentSink, SegmentTransport, SegmentedAssetBackend, add_asset,
    allocate_anonymous_handle,
    cooked::{AssetBuildManifest, AssetSegmentDescriptor, encode_npak},
};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{Entity, Mut, World};
use nara_render_2d::{
    Camera, FlatViewPlugin,
    gpu::SpriteTilePass,
    lighting::{
        LightOccluder2d, LightShadow2d, Lighting2d, LightingDefaults2d, PointLight2d, SpotLight2d,
    },
    sprite::{Sprite, TextureRegion},
    sprite_render::SpriteRenderPlugin,
};
#[cfg(feature = "shader-reflect")]
use nara_render_2d::{
    gpu::MaterialDrawDiagnostics2d,
    material::{
        AlphaMode, Material2dDeclaration, Material2dGeneration, MaterialParameters,
        MaterialTextureDeclaration, Vec4,
    },
};
use nara_render_core::{
    Extent2d, ExtractedViews, PostProcessMode, RenderImage2d, RenderImagePacket,
    RenderImageTargets, RenderPlugin, RenderTarget, build_image_render_frame_packet,
    gpu::{
        GpuContext, GpuDeviceRequirements, GpuFeatureTier, RenderInput, RenderReport, Renderer,
        WgpuImageOutput, WgpuNativeWorkStats, readback_rgba8,
    },
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImagePreparePlugin},
};
use nara_render_host::write_rgba8_png;
use nara_scene::spatial::{SpatialPlugin, Transform};

mod tier1;

const WIDTH: u32 = 192;
const HEIGHT: u32 = 160;
const VIEW_HEIGHT: f32 = 8.0;
const PIXELS_PER_UNIT: f32 = HEIGHT as f32 / VIEW_HEIGHT;
const FLAT_NORMAL: [u8; 4] = [128, 128, 255, 255];

#[test]
#[ignore = "requires a native WGPU adapter"]
fn srgb_normal_interpolates_in_tangent_space() {
    let (mut app, image) = fixture();
    let world = app.world_mut().unwrap();
    let flat = image_asset(world, 1, 1, [FLAT_NORMAL]);
    let srgb = add_asset(
        world,
        ImageAsset::new(
            ImageExtent::new(2, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            vec![26, 128, 255, 255, 229, 128, 255, 255],
        )
        .unwrap(),
    )
    .unwrap();
    // The center of the sprite lands exactly on a pixel center, so its UV is (0.5, 0.5).
    let center = 0.5 / PIXELS_PER_UNIT;
    let sprite = world
        .spawn((
            Sprite::from_color(Vec2::splat(5.0), Color::rgb(0.65, 0.65, 0.65))
                .with_normal_map(flat),
            Transform::from_xy(center, -center),
        ))
        .id();
    spawn_side_light(world);

    let mut probe = Probe::new(app, image);
    let expected = red(&probe.frame().0, center, -center);
    probe.edit(|world| world.get_mut::<Sprite>(sprite).unwrap().normal_map = Some(srgb));
    let pixels = probe.frame().0;
    let midpoint = red(&pixels, center, -center);
    assert!(
        midpoint.abs_diff(expected) <= 1,
        "midpoint={midpoint}, flat={expected}"
    );
    assert!(red(&pixels, 1.0, -center).saturating_sub(red(&pixels, -1.0, -center)) > 30);
    probe.runtime.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn adjacent_normal_atlas_frames_do_not_bleed_under_flips() {
    let (mut app, image) = fixture();
    let world = app.world_mut().unwrap();
    let toward = normal_pixel(Vec3::new(0.64, 0.64, 0.42));
    let away = normal_pixel(Vec3::new(-0.64, -0.64, 0.42));
    let isolated = image_asset(world, 1, 1, [toward]);
    let horizontal = image_asset(world, 2, 1, [toward, away]);
    let vertical = image_asset(world, 1, 2, [toward, away]);
    let sprite = world
        .spawn(Sprite::from_color(Vec2::splat(5.0), Color::WHITE).with_normal_map(isolated))
        .id();
    spawn_side_light(world);

    let mut probe = Probe::new(app, image);
    for (atlas, size) in [
        (horizontal, Vec2::new(0.5, 1.0)),
        (vertical, Vec2::new(1.0, 0.5)),
    ] {
        for flip in [false, true] {
            probe.edit(|world| {
                let mut sprite = world.get_mut::<Sprite>(sprite).unwrap();
                sprite.flip_x = flip;
                sprite.flip_y = !flip;
                sprite.normal_map = Some(isolated);
                sprite.texture_region = None;
            });
            let isolated = probe.frame().0;
            probe.edit(|world| {
                let mut sprite = world.get_mut::<Sprite>(sprite).unwrap();
                sprite.normal_map = Some(atlas);
                sprite.texture_region = Some(TextureRegion::new(Vec2::ZERO, size));
            });
            let atlased = probe.frame().0;
            let changed = isolated
                .as_chunks::<4>()
                .0
                .iter()
                .zip(atlased.as_chunks::<4>().0.iter())
                .filter(|(expected, actual)| expected != actual)
                .count();
            assert_eq!(changed, 0, "atlas frame size={size:?}, flip_x={flip}");
        }
    }
    probe.runtime.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pending_normal_image_matches_the_first_resident_flat_frame() {
    let (mut app, image) = fixture();
    let map = allocate_anonymous_handle().unwrap();
    let world = app.world_mut().unwrap();
    let sprite = world
        .spawn(Sprite::from_color(Vec2::splat(5.0), Color::WHITE).with_normal_map(map))
        .id();
    spawn_side_light(world);
    let mut probe = Probe::new(app, image);
    let pending = probe.frame().0;
    probe.edit(|world| {
        let image = ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            FLAT_NORMAL.to_vec(),
        )
        .unwrap();
        world.resource_scope(|world, mut images: Mut<Assets<ImageAsset>>| {
            world.resource_scope(|world, mut states: Mut<AssetStates>| {
                images
                    .commit_loaded(
                        map,
                        image,
                        &mut states,
                        &mut world.resource_mut::<AssetEvents>(),
                    )
                    .unwrap();
            });
        });
    });
    let (resident, work) = probe.frame();
    assert_eq!(
        work.issued_texture_write_calls, 1,
        "the flat map must now be resident"
    );
    assert_eq!(pending, resident);
    probe.edit(|world| world.get_mut::<Sprite>(sprite).unwrap().normal_map = None);
    let absent = red(&probe.frame().0, 0.0, 0.0);
    let pending_center = red(&pending, 0.0, 0.0);
    assert!(
        absent.saturating_sub(pending_center) > 25,
        "absent={absent}, pending={pending_center}"
    );
    probe.runtime.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn optional_normal_map_survives_oversized_and_busy_staging() {
    const BUDGET: usize = 128 * 1024;
    let (mut app, image) = fixture();
    let world = app.world_mut().unwrap();
    let backend = staging_backend(BUDGET);
    world.insert_resource(RuntimeAssetSource::new(backend.clone()));
    let tilted = normal_pixel(Vec3::new(0.96, 0.0, 0.28));
    let oversized = add_asset(
        world,
        ImageAsset::new(
            ImageExtent::new(256, 256),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            tilted.repeat(256 * 256),
        )
        .unwrap(),
    )
    .unwrap();
    let uploadable = image_asset(world, 128, 128, std::iter::repeat_n(tilted, 128 * 128));
    let flat = image_asset(world, 1, 1, [FLAT_NORMAL]);
    let sprite = world
        .spawn(Sprite::from_color(Vec2::splat(5.0), Color::WHITE))
        .id();
    spawn_side_light(world);

    let mut probe = Probe::new(app, image);
    probe
        .renderer
        .context()
        .callbacks()
        .set_wake_hook(Some(std::sync::Arc::new(|| {})));
    probe.frame(); // Warm the albedo binding before testing the optional normal upload alone.
    let occupied = backend.reserve_gpu_staging(BUDGET).unwrap();
    probe.edit(|world| world.get_mut::<Sprite>(sprite).unwrap().normal_map = Some(oversized));
    let oversized = probe.frame().0;
    let _ = probe.renderer.context().callbacks().take_redraw_request();
    probe.edit(|world| world.get_mut::<Sprite>(sprite).unwrap().normal_map = Some(uploadable));
    let busy = probe.frame().0;
    assert!(probe.renderer.context().callbacks().take_redraw_request());
    drop(occupied);
    let uploaded = probe.frame().0;
    probe.edit(|world| world.get_mut::<Sprite>(sprite).unwrap().normal_map = Some(flat));
    let flat = probe.frame().0;
    assert_eq!(oversized, flat);
    assert_eq!(busy, flat);
    assert!(red(&uploaded, 0.0, 0.0).saturating_sub(red(&flat, 0.0, 0.0)) > 25);
    probe.renderer.check_errors().unwrap();
    probe.runtime.finish().unwrap();
}

fn spawn_side_light(world: &mut World) {
    world.spawn((
        PointLight2d {
            radius: 10.0,
            intensity: 2.1,
            ..Default::default()
        },
        Transform::from_xy(3.8, 0.0),
    ));
}

fn staging_backend(gpu_staging_bytes: usize) -> SegmentedAssetBackend {
    struct NoTransfers;

    impl SegmentTransport for NoTransfers {
        fn get(&self, _: SegmentGet, _: SegmentSink) -> Result<Box<dyn Send + Sync>, SegmentError> {
            panic!("resident test images do not require segment transfers");
        }
    }

    let pack = encode_npak(&[]).unwrap();
    SegmentedAssetBackend::new(
        AssetBuildManifest::new(
            AssetSegmentDescriptor {
                byte_len: pack.len() as u64,
                digest: blake3::hash(&pack),
                product_count: 0,
                dependencies: Vec::new(),
            },
            Vec::new(),
            Default::default(),
        )
        .unwrap(),
        NoTransfers,
        SegmentBudgetConfig {
            gpu_staging_bytes,
            ..Default::default()
        },
    )
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn point_light_reverses_relief_and_respects_sprite_orientation() {
    let (mut app, image) = fixture();
    let world = app.world_mut().unwrap();
    let (albedo, sphere) = sphere_images(world);
    let side = image_asset(
        world,
        2,
        1,
        [
            normal_pixel(Vec3::new(-0.96, 0.0, 0.28)),
            normal_pixel(Vec3::new(0.96, 0.0, 0.28)),
        ],
    );
    let tilted = image_asset(world, 1, 1, [normal_pixel(Vec3::new(-0.96, 0.0, 0.28))]);
    let up = image_asset(world, 1, 1, [normal_pixel(Vec3::new(0.0, 0.96, 0.28))]);
    let sprite = world
        .spawn(Sprite::from_image(albedo, Vec2::splat(5.0)).with_normal_map(sphere))
        .id();
    let light = world
        .spawn((
            PointLight2d {
                radius: 10.0,
                intensity: 2.1,
                ..Default::default()
            },
            Transform::from_xy(-3.8, 0.0),
        ))
        .id();
    let mut probe = Probe::new(app, image);
    let (left, _) = probe.frame();
    probe.edit(|world| world.get_mut::<Transform>(light).unwrap().translation.x = 3.8);
    let (right, _) = probe.frame();
    let left_pair = [red(&left, -1.5, 0.0), red(&left, 1.5, 0.0)];
    let right_pair = [red(&right, -1.5, 0.0), red(&right, 1.5, 0.0)];
    assert!(
        left_pair[0].saturating_sub(left_pair[1]) > 60,
        "left light: {left_pair:?}"
    );
    assert!(
        right_pair[1].saturating_sub(right_pair[0]) > 60,
        "right light: {right_pair:?}"
    );
    assert!(left_pair[0].abs_diff(right_pair[1]) <= 4);
    assert!(left_pair[1].abs_diff(right_pair[0]) <= 4);

    // A uniform tilted map isolates the normal transform from the UV reversal itself.
    probe.edit(|world| {
        *world.get_mut::<Sprite>(sprite).unwrap() =
            Sprite::from_color(Vec2::splat(4.8), Color::rgb(0.65, 0.43, 0.20))
                .with_normal_map(tilted);
        world.get_mut::<Transform>(light).unwrap().translation.x = -3.8;
    });
    let (facing, _) = probe.frame();
    probe.edit(|world| world.get_mut::<Sprite>(sprite).unwrap().flip_x = true);
    let (flip_x, _) = probe.frame();
    let horizontal = [red(&facing, 0.0, 0.0), red(&flip_x, 0.0, 0.0)];
    assert!(
        horizontal[0].saturating_sub(horizontal[1]) > 60,
        "flip X: {horizontal:?}"
    );

    probe.edit(|world| {
        let mut sprite = world.get_mut::<Sprite>(sprite).unwrap();
        sprite.flip_x = false;
        sprite.normal_map = Some(up);
        world
            .get_mut::<Transform>(light)
            .unwrap()
            .set_xy(Vec2::new(0.0, 3.8));
    });
    let (facing, _) = probe.frame();
    probe.edit(|world| world.get_mut::<Sprite>(sprite).unwrap().flip_y = true);
    let (flip_y, _) = probe.frame();
    let vertical = [red(&facing, 0.0, 0.0), red(&flip_y, 0.0, 0.0)];
    assert!(
        vertical[0].saturating_sub(vertical[1]) > 60,
        "flip Y: {vertical:?}"
    );

    probe.edit(|world| {
        let mut sprite = world.get_mut::<Sprite>(sprite).unwrap();
        sprite.flip_y = false;
        sprite.normal_map = Some(side);
        world
            .get_mut::<Transform>(light)
            .unwrap()
            .set_xy(Vec2::new(0.0, -3.8));
    });
    let (unrotated, _) = probe.frame();
    probe.edit(|world| {
        world.get_mut::<Transform>(sprite).unwrap().rotation =
            nara_core::Quat::from_rotation_z(FRAC_PI_2)
    });
    let (rotated, _) = probe.frame();
    let before = red(&unrotated, 0.0, -1.3);
    let rotated_pair = [red(&rotated, 0.0, -1.3), red(&rotated, 0.0, 1.3)];
    assert!(
        rotated_pair[0].saturating_sub(rotated_pair[1]) > 60,
        "90° rotation: {rotated_pair:?}"
    );
    assert!(
        rotated_pair[0].saturating_sub(before) > 30,
        "rotated {rotated_pair:?}, original {before}"
    );
    eprintln!(
        "point light red probes left={left_pair:?} right={right_pair:?} flip_x={horizontal:?} flip_y={vertical:?} rotated_bottom_top={rotated_pair:?} (unrotated bottom={before})"
    );

    if let Some(path) = std::env::var_os("NARA_2D_NORMAL_MAP_CAPTURE") {
        let stride = WIDTH as usize * 4;
        let mut pixels = Vec::new();
        for row in 0..HEIGHT as usize {
            for panel in [&left, &right, &rotated] {
                pixels.extend_from_slice(&panel[row * stride..(row + 1) * stride]);
            }
        }
        write_rgba8_png(path, 3 * WIDTH, HEIGHT, &pixels).unwrap();
    }
    probe.runtime.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn spotlight_penumbra_and_flat_sprites_survive_normal_lighting() {
    let (mut app, image) = fixture();
    let world = app.world_mut().unwrap();
    let normal = image_asset(world, 1, 1, [normal_pixel(Vec3::new(-0.68, 0.0, 0.73))]);
    world.spawn(Sprite::from_color(
        Vec2::splat(12.0),
        Color::rgb(0.36, 0.38, 0.42),
    ));
    let sprite = world
        .spawn((
            Sprite::from_color(Vec2::new(4.7, 7.8), Color::rgba(0.8, 0.55, 0.32, 0.72))
                .with_layer(1),
            Transform::from_xy(2.0, 0.0),
        ))
        .id();
    let light = world
        .spawn((
            SpotLight2d {
                radius: 13.0,
                intensity: 1.8,
                inner_angle: 0.38,
                outer_angle: 0.55,
                ..Default::default()
            },
            LightShadow2d {
                source_radius: 0.65,
                ..Default::default()
            },
            Transform::from_xy(-3.6, 0.0),
        ))
        .id();
    world.spawn((
        LightOccluder2d {
            half_extents: Vec2::new(0.18, 0.39),
        },
        Transform::from_xy(-1.6, 0.0),
    ));
    let mut probe = Probe::new(app, image);
    let (baseline, _) = probe.frame();
    for _ in 0..3 {
        let (warm, work) = probe.frame();
        assert_eq!(warm, baseline);
        assert_no_allocations(work);
    }
    probe.edit(|world| world.get_mut::<Sprite>(sprite).unwrap().normal_map = Some(normal));
    let (shadowed, _) = probe.frame();
    for (flat_row, mixed_row) in baseline
        .as_chunks::<{ WIDTH as usize * 4 }>()
        .0
        .iter()
        .zip(shadowed.as_chunks::<{ WIDTH as usize * 4 }>().0)
    {
        // Composited lighting stores base RGB in an FP16 layer before lighting it.
        // Forward lighting can quantize the final RGB one sRGB code value differently.
        for (flat, mixed) in flat_row.as_chunks::<4>().0[..80]
            .iter()
            .zip(&mixed_row.as_chunks::<4>().0[..80])
        {
            assert_eq!(flat[3], mixed[3]);
            assert!(
                flat[..3]
                    .iter()
                    .zip(&mixed[..3])
                    .all(|(a, b)| a.abs_diff(*b) <= 1),
                "flat composited pixel {flat:?} differs from forward pixel {mixed:?}"
            );
        }
    }
    for _ in 0..3 {
        let (warm, work) = probe.frame();
        assert_eq!(warm, shadowed);
        assert_no_allocations(work);
    }
    probe.edit(|world| world.get_mut::<LightShadow2d>(light).unwrap().casts_shadows = false);
    let (open, _) = probe.frame();
    let blocked = red(&shadowed, 2.5, 0.0);
    let unblocked = red(&open, 2.5, 0.0);
    let outside = red(&open, 0.0, 3.7);
    let ambient = red(&shadowed, 0.0, 3.7);
    assert_eq!(ambient, outside);
    assert!(
        unblocked.saturating_sub(blocked) > 60,
        "umbra={blocked}, open={unblocked}"
    );
    let partial = (0..49)
        .filter(|step| {
            let y = *step as f32 * 0.05;
            let shaded = red(&shadowed, 2.5, y);
            shaded.saturating_sub(blocked) > 10 && red(&open, 2.5, y).saturating_sub(shaded) > 10
        })
        .count();
    assert!(
        partial >= 2,
        "expected a smooth shadow edge, got {partial} intermediate pixels"
    );
    let lit_and_open = [red(&shadowed, 2.5, 3.4), red(&open, 2.5, 3.4)];
    assert!(
        lit_and_open[0].abs_diff(lit_and_open[1]) <= 2,
        "fully lit probes {lit_and_open:?}"
    );
    probe.edit(|world| {
        world.get_mut::<LightShadow2d>(light).unwrap().casts_shadows = true;
        world.get_mut::<Sprite>(sprite).unwrap().normal_map = None;
    });
    assert_eq!(probe.frame().0, baseline);
    eprintln!(
        "spotlight red probes umbra={blocked} open={unblocked} outside_cone={outside} penumbra_pixels={partial}; flat RGB delta <= 1; 3 flat and 3 normal/JFA warm frames each allocated 0 GPU buffers and 0 textures"
    );
    probe.runtime.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn subtexel_motion_reuses_shadow_seeds_and_a_long_pan_refreshes_them() {
    let (mut app, image) = fixture();
    let world = app.world_mut().unwrap();
    let camera = world
        .query::<(nara_ecs::Entity, &Camera)>()
        .iter(world)
        .next()
        .unwrap()
        .0;
    world.spawn(Sprite::from_color(Vec2::splat(30.0), Color::WHITE));
    world.spawn((
        PointLight2d {
            radius: 15.,
            ..Default::default()
        },
        LightShadow2d::default(),
        Transform::from_xy(-2., 0.),
    ));
    world.spawn(LightOccluder2d {
        half_extents: Vec2::splat(0.5),
    });
    let mut probe = Probe::new(app, image);
    let seed_min = u64::from(WIDTH) * u64::from(HEIGHT) * 16;
    let (_, initial) = probe.frame();
    assert!(initial.total_uploaded_bytes >= seed_min);
    let mut pan = |x| {
        probe.edit(|world| world.get_mut::<Transform>(camera).unwrap().translation.x = x);
        probe.frame().1
    };
    for x in [0.01, -0.01, 0.] {
        let work = pan(x);
        assert!(work.total_uploaded_bytes < seed_min, "{work:?}");
    }
    assert!(pan(2.5).total_uploaded_bytes >= seed_min);
    probe.runtime.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn soft_shadow_checks_the_tail_past_a_long_parallel_wall() {
    let (mut app, image) = fixture();
    let world = app.world_mut().unwrap();
    let ray_y = -0.5 / PIXELS_PER_UNIT;
    world.spawn(Sprite::from_color(
        Vec2::splat(12.0),
        Color::rgb(0.4, 0.4, 0.4),
    ));
    world.spawn((
        PointLight2d {
            radius: 14.0,
            intensity: 4.0,
            ..Default::default()
        },
        LightShadow2d {
            source_radius: 0.07,
            ..Default::default()
        },
        Transform::from_xy(-4.2, ray_y),
    ));
    // Adjacent cells keep distance stepping near its minimum over most of the 168-pixel ray.
    world.spawn((
        LightOccluder2d {
            half_extents: Vec2::new(4.0, 0.045),
        },
        Transform::from_xy(0.0, ray_y + 0.15),
    ));
    let mut probe = Probe::new(app, image);
    let open = red(&probe.frame().0, 4.2, ray_y);
    probe.edit(|world| {
        world.spawn((
            LightOccluder2d {
                half_extents: Vec2::new(0.09, 0.12),
            },
            Transform::from_xy(-3.65, ray_y),
        ));
    });
    let shadow = red(&probe.frame().0, 4.2, ray_y);
    assert!(
        open.saturating_sub(shadow) >= 25,
        "far blocker should extinguish the tail, open={open}, blocked={shadow}"
    );
    probe.runtime.finish().unwrap();
}

#[cfg(feature = "shader-reflect")]
#[derive(MaterialParameters)]
#[material(crate = nara_render_2d::material)]
struct OverlayParameters {
    #[material(id = "color")]
    color: Vec4,
}

#[cfg(feature = "shader-reflect")]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn normal_lighting_keeps_custom_texture_slots_discard_and_blending() {
    let (mut app, image) = fixture();
    let world = app.world_mut().unwrap();
    let normal = image_asset(world, 1, 1, [normal_pixel(Vec3::new(-0.8, 0.0, 0.6))]);
    let red_texture = image_asset(world, 1, 1, [[255, 0, 0, 255]]);
    let mut textures = Vec::new();
    let mut bindings = BTreeMap::new();
    let mut samples = Vec::new();
    for slot in 1..=8 {
        let id = format!("tex-{slot}");
        let name = format!("tex_{slot}");
        samples.push(format!("textureSample({name}, sprite_sampler, uv)"));
        textures.push(MaterialTextureDeclaration::new(&id, name, slot).unwrap());
        bindings.insert(id, nara_asset::TextureRef::handle(red_texture));
    }
    let source = format!(
        "fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {{
            let color = ({}) * 0.125;
            if uv.x < 0.5 || nara_view.viewport.z < 1.0 {{ discard; }}
            return color * sampled * tint * material_parameters.color;
        }}",
        samples.join(" + "),
    );
    let declaration = Material2dDeclaration::from_parameters::<OverlayParameters>(
        "test.normal-overlay",
        1,
        AlphaMode::Blend(nara_asset::BlendMode::Straight),
        textures,
    )
    .unwrap();
    let binding = Material2dGeneration::from_shader_source(declaration, &source)
        .unwrap()
        .bind(
            &OverlayParameters {
                color: Vec4::new(1.0, 1.0, 1.0, 0.5),
            },
            bindings,
        )
        .unwrap();
    world.spawn(Sprite::from_color(
        Vec2::splat(12.0),
        Color::rgb(0.0, 0.0, 0.8),
    ));
    world.spawn((
        PointLight2d {
            radius: 10.0,
            intensity: 2.0,
            ..Default::default()
        },
        Transform::from_xy(-3.6, 0.0),
    ));
    let mut probe = Probe::new(app, image);
    let (background, _) = probe.frame();
    probe.edit(|world| {
        world.spawn((
            Sprite::from_color(Vec2::splat(5.0), Color::WHITE)
                .with_layer(1)
                .with_normal_map(normal),
            binding,
        ));
    });
    let (blended, _) = probe.frame();
    let rejected = probe
        .runtime
        .world()
        .resource::<MaterialDrawDiagnostics2d>()
        .take();
    assert!(
        rejected.is_empty(),
        "custom pipeline rejected: {rejected:?}"
    );
    assert_eq!(pixel(&blended, -1.0, 0.0), pixel(&background, -1.0, 0.0));
    let blend_pixel = pixel(&blended, 1.0, 0.0);
    assert!(blend_pixel[0] > 100, "{blend_pixel:?}");
    assert!(blend_pixel[2] < pixel(&background, 1.0, 0.0)[2]);

    probe.edit(|world| {
        world.spawn(
            Sprite::from_color(Vec2::splat(5.0), Color::rgba(0.45, 0.0, 0.0, 0.5))
                .with_layer(2)
                .with_alpha_mode(AlphaMode::Blend(nara_asset::BlendMode::Additive))
                .with_normal_map(normal),
        );
    });
    let (added, _) = probe.frame();
    let add_pixel = pixel(&added, 1.0, 0.0);
    assert!(
        add_pixel[0].saturating_sub(blend_pixel[0]) > 12,
        "{blend_pixel:?} to {add_pixel:?}"
    );
    assert_eq!(add_pixel[1..], blend_pixel[1..]);
    eprintln!(
        "eight-texture material red/green/blue/alpha probes: blended={blend_pixel:?} additive={add_pixel:?}"
    );
    probe.runtime.finish().unwrap();
}

fn fixture() -> (App, RenderImagePacket) {
    let packet = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(WIDTH, HEIGHT).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    let (app, _) = fixture_for(packet, VIEW_HEIGHT);
    (app, packet)
}

fn fixture_for(packet: RenderImagePacket, view_height: f32) -> (App, Entity) {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<RenderImageTargets>().insert(packet);
    world.insert_resource(LightingDefaults2d(Lighting2d {
        ambient: Color::rgb(0.035, 0.035, 0.035),
    }));
    let camera = world
        .spawn(
            Camera::default()
                .with_target(RenderTarget::Image(packet.image()))
                .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                    height: view_height,
                    zoom: 1.0,
                    near: 0.1,
                    far: 1000.0,
                })
                .unwrap()
                .with_clear_color(Some(Color::rgb(0.009, 0.013, 0.021))),
        )
        .id();
    (app, camera)
}

fn image_asset(
    world: &mut World,
    width: u32,
    height: u32,
    pixels: impl IntoIterator<Item = [u8; 4]>,
) -> Handle<ImageAsset> {
    let image = ImageAsset::new(
        ImageExtent::new(width, height),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixels.into_iter().flatten().collect(),
    )
    .unwrap();
    add_asset(world, image).unwrap()
}

fn normal_pixel(normal: Vec3) -> [u8; 4] {
    let [r, g, b] = normal
        .normalize()
        .to_array()
        .map(|channel| ((channel * 0.5 + 0.5) * 255.0).round() as u8);
    [r, g, b, 255]
}

fn sphere_images(world: &mut World) -> (Handle<ImageAsset>, Handle<ImageAsset>) {
    const SIDE: u32 = 128;
    let mut albedo = Vec::new();
    let mut normals = Vec::new();
    for y in 0..SIDE {
        for x in 0..SIDE {
            let xy = Vec2::new(x as f32 + 0.5, SIDE as f32 - y as f32 - 0.5) * (2.0 / SIDE as f32)
                - Vec2::ONE;
            let radius_squared = xy.length_squared();
            let alpha = ((1.0 - xy.length()) * SIDE as f32 * 0.5).clamp(0.0, 1.0);
            albedo.push([178, 200, 227, (alpha * 255.0).round() as u8]);
            normals.push(normal_pixel(
                xy.extend((1.0 - radius_squared).max(0.0).sqrt()),
            ));
        }
    }
    (
        image_asset(world, SIDE, SIDE, albedo),
        image_asset(world, SIDE, SIDE, normals),
    )
}

fn red(pixels: &[u8], x: f32, y: f32) -> u8 {
    pixel(pixels, x, y)[0]
}

fn pixel(pixels: &[u8], x: f32, y: f32) -> [u8; 4] {
    let column = (WIDTH as f32 * 0.5 + x * PIXELS_PER_UNIT).floor() as usize;
    let row = (HEIGHT as f32 * 0.5 - y * PIXELS_PER_UNIT).floor() as usize;
    let offset = (row * WIDTH as usize + column) * 4;
    pixels[offset..offset + 4].try_into().unwrap()
}

fn assert_no_allocations(work: WgpuNativeWorkStats) {
    assert_eq!(work.created_buffer_calls, 0, "{work:?}");
    assert_eq!(work.created_texture_calls, 0, "{work:?}");
}

struct Probe {
    runtime: RuntimeInstance,
    renderer: Renderer,
    image: RenderImagePacket,
    frame: u64,
}

impl Probe {
    fn new(app: App, image: RenderImagePacket) -> Self {
        Self::with_tier(app, image, None)
    }

    fn with_tier(app: App, image: RenderImagePacket, tier: Option<GpuFeatureTier>) -> Self {
        Self::with_device(
            app,
            image,
            GpuDeviceRequirements {
                max_feature_tier: tier,
                ..Default::default()
            },
        )
    }

    fn with_device(
        app: App,
        image: RenderImagePacket,
        requirements: GpuDeviceRequirements,
    ) -> Self {
        let tier = requirements.max_feature_tier;
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        descriptor.backends = if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        };
        let gpu = GpuContext::request_with_requirements(
            wgpu::Instance::new(descriptor),
            None,
            requirements,
        )
        .unwrap();
        if let Some(tier) = tier {
            assert_eq!(gpu.feature_tier(), tier);
        }
        let adapter = gpu.adapter().get_info();
        assert_eq!(
            adapter.backend,
            if cfg!(target_os = "macos") {
                wgpu::Backend::Metal
            } else {
                wgpu::Backend::Vulkan
            }
        );
        let limits = gpu.device().limits();
        eprintln!(
            "2D normal lighting adapter: {adapter:?}; stage limits textures/samplers/storage buffers: {}/{}/{}",
            limits.max_sampled_textures_per_shader_stage,
            limits.max_samplers_per_shader_stage,
            limits.max_storage_buffers_per_shader_stage,
        );
        let mut renderer = Renderer::new(gpu);
        SpriteTilePass::register(renderer.passes_mut()).unwrap();
        Self {
            runtime: RuntimeInstance::start(app).unwrap(),
            renderer,
            image,
            frame: 0,
        }
    }

    fn edit(&mut self, edit: impl FnOnce(&mut World)) {
        let outcome = self
            .runtime
            .with_driver_scope(|scope| scope.with_world_mut(edit))
            .unwrap();
        assert!(outcome.post_operation_fault.is_none());
    }

    fn frame(&mut self) -> (Vec<u8>, WgpuNativeWorkStats) {
        let (output, work) = self.render();
        let pixels =
            readback_rgba8(self.renderer.context(), output.native_texture().unwrap()).unwrap();
        (pixels, work)
    }

    fn render(&mut self) -> (WgpuImageOutput, WgpuNativeWorkStats) {
        let (output, report) = self.render_report();
        (output, report.work)
    }

    fn render_report(&mut self) -> (WgpuImageOutput, RenderReport) {
        self.frame += 1;
        self.runtime.drive(Duration::from_millis(17)).unwrap();
        let world = self.runtime.world();
        let packet = build_image_render_frame_packet(
            self.runtime.generation().into(),
            self.frame,
            world.resource::<ExtractedViews>(),
            self.image,
        )
        .unwrap()
        .unwrap();
        self.renderer
            .render_to_image(world, &RenderInput::capture(world, packet))
            .unwrap()
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn directional_normal_basis_and_jfa_distance_penumbra() {
    use nara_render_2d::DirectionalLight2d;
    let (mut app, image) = fixture();
    let world = app.world_mut().unwrap();
    let sun = DirectionalLight2d::default()
        .with_direction(Vec2::X)
        .with_elevation(0.0)
        .with_shadow_distance(3.0);
    let light = world.spawn(sun).id();
    let normal = image_asset(world, 1, 1, [normal_pixel(Vec3::NEG_X)]);
    let receiver = world
        .spawn(Sprite::from_color(Vec2::splat(12.0), Color::WHITE).with_normal_map(normal))
        .id();
    world.spawn(LightOccluder2d::rect(Vec2::new(0.25, 1.5)));
    let mut probe = Probe::new(app, image);
    let hard = probe.frame().0;
    assert!(red(&hard, -2.0, 0.0) > 220);
    assert!(red(&hard, 2.0, 0.0) < 80);
    assert!(red(&hard, 4.0, 0.0) > 220);
    probe.edit(|world| {
        world
            .entity_mut(light)
            .insert(sun.with_angular_radius(0.35));
    });
    let soft = probe.frame().0;
    let edge = red(&soft, 2.0, 1.0);
    assert!(
        edge > red(&soft, 2.0, 0.0) + 15 && edge + 15 < red(&hard, 2.0, 1.0),
        "edge={edge}"
    );
    probe.edit(|world| {
        world.entity_mut(light).insert(sun.with_cast_shadows(false));
    });
    assert!(red(&probe.frame().0, 2.0, 0.0) > 220);
    probe.edit(|world| world.get_mut::<Sprite>(receiver).unwrap().flip_x = true);
    assert!(red(&probe.frame().0, -2.0, 0.0) < 80);
    probe.edit(|world| {
        world
            .entity_mut(light)
            .insert(sun.with_direction(Vec2::NEG_X));
    });
    let reversed = probe.frame().0;
    assert!(red(&reversed, -2.0, 0.0) < 80 && red(&reversed, 2.0, 0.0) > 220);
    probe.edit(|world| world.get_mut::<Sprite>(receiver).unwrap().normal_map = None);
    let flat = probe.frame().0;
    assert!(red(&flat, -2.0, 0.0) < 80 && red(&flat, 2.0, 0.0) > 220);
    if let Some(dir) = std::env::var_os("NARA_WAVE95C_CAPTURE_DIR") {
        for (name, pixels) in [("hard", hard), ("soft", soft), ("reversed", reversed)] {
            write_rgba8_png(
                std::path::Path::new(&dir).join(format!("{name}.png")),
                WIDTH,
                HEIGHT,
                &pixels,
            )
            .unwrap();
        }
    }
    probe.runtime.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn directional_shadow_tail_accumulates_penumbra_along_a_parallel_wall() {
    use nara_render_2d::DirectionalLight2d;
    let (mut app, image) = fixture();
    let world = app.world_mut().unwrap();
    let ray_y = -0.5 / PIXELS_PER_UNIT;
    world.spawn(Sprite::from_color(Vec2::splat(12.0), Color::WHITE));
    world.spawn((
        LightOccluder2d {
            half_extents: Vec2::new(4.25, 0.045),
        },
        Transform::from_xy(0.0, ray_y + 0.10),
    ));
    // Adjacent seeds force half-texel steps (0.025 units), so both lengths
    // reach the DDA tail after 96 steps (2.4 units).
    let sun = DirectionalLight2d::default()
        .with_direction(Vec2::X)
        .with_angular_radius(0.0125);
    let entity = world.spawn(sun.with_shadow_distance(4.0)).id();
    let mut probe = Probe::new(app, image);
    let short = red(&probe.frame().0, 4.0, ray_y);
    probe.edit(|world| {
        world
            .entity_mut(entity)
            .insert(sun.with_shadow_distance(8.0));
    });
    let pixels = probe.frame().0;
    let long = red(&pixels, 4.0, ray_y);
    assert!(
        long > 60 && short.saturating_sub(long) > 15,
        "short={short}, long={long}"
    );
    if let Some(dir) = std::env::var_os("NARA_WAVE95C_CAPTURE_DIR") {
        write_rgba8_png(
            std::path::Path::new(&dir).join("shadow-tail.png"),
            WIDTH,
            HEIGHT,
            &pixels,
        )
        .unwrap();
    }
    probe.runtime.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn nine_slice_surface_matches_sprite_normal_map() {
    use nara_render_2d::sprite::{NineSlice, SpriteScaleMode};
    use nara_render_data::LightSurface2d;

    let (mut app, image) = fixture();
    let world = app.world_mut().unwrap();
    let (color, normal) = sphere_images(world);
    let sprite = Sprite::from_image(color, Vec2::new(6., 5.))
        .with_scale_mode(SpriteScaleMode::Sliced(NineSlice::new(1., 1., 1., 1.)));
    let id = world.spawn(sprite.clone().with_normal_map(normal)).id();
    spawn_side_light(world);
    let mut probe = Probe::new(app, image);
    let reference = probe.frame().0;
    probe.edit(|world| {
        world.entity_mut(id).insert((
            sprite,
            LightSurface2d {
                normal_map: Some(normal.into()),
                ..Default::default()
            },
        ));
    });
    let surface = probe.frame().0;
    assert!(red(&surface, 1., 0.) > red(&surface, -1., 0.));
    assert!(
        reference
            .iter()
            .zip(&surface)
            .all(|(a, b)| a.abs_diff(*b) <= 1)
    );
    if let Some(path) = std::env::var_os("NARA_2D_NORMAL_MAP_CAPTURE") {
        write_rgba8_png(path, WIDTH, HEIGHT, &surface).unwrap();
    }
    probe.runtime.finish().unwrap();
}
