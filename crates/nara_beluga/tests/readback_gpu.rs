#![cfg(not(target_family = "wasm"))]
#![forbid(unsafe_code)]

use beluga_core::{
    AlphaEncoding, AtlasPageData, AttachmentData, BlendMode, BoneData, ClipScope, InheritMode,
    LocalBonePose, RigData, SlotData,
};
use nara_app::{App, FixedTime};
use nara_asset::{
    AssetPlugin, AssetSlot, Assets, add_asset,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_beluga::{BelugaAsset, BelugaPageTextures, BelugaPlugins, BelugaPresentation, BelugaSim};
use nara_core::{Color, Vec3};
use nara_render_2d::{
    Camera, FlatViewPlugin,
    lighting::{Lighting2d, LightingDefaults2d, PointLight2d},
    sprite_render::SpriteRenderPlugin,
};
use nara_render_core::{
    Extent2d, PostProcessMode, RenderImage2d, RenderImagePacket, RenderPlugin, RenderTarget,
    image::ImagePreparePlugin,
};
use nara_render_data::CameraProjection;
use nara_render_host::{OffscreenRunner, OffscreenRunnerConfig};
use nara_scene::spatial::{SpatialPlugin, Transform};
use std::{path::PathBuf, sync::Arc, time::Duration};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 320;
const CLEAR: Color = Color::rgb(0.012, 0.018, 0.036);

fn normal_to_rgba8(n: Vec3) -> [u8; 4] {
    let n = n.normalize();
    let enc = |v: f32| ((v * 0.5 + 0.5).clamp(0.0, 1.0) * 255.0).round() as u8;
    [enc(n.x), enc(n.y), enc(n.z), 255]
}

fn build_albedo_image() -> ImageAsset {
    // 64x64 RGBA8 sRGB texture:
    // - Upper half (y < 32): bright neutral-white band so light tint & normal shading dominate.
    // - Lower half (y >= 32): dark charcoal band so two-color dark_color tint visibly emerges.
    let size = 64u32;
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let border = x < 2 || x >= size - 2 || y < 2 || y >= size - 2;
            let rgba = if border {
                [230, 235, 245, 255]
            } else if y < size / 2 {
                [240, 240, 240, 255]
            } else {
                [28, 28, 28, 255]
            };
            pixels.extend_from_slice(&rgba);
        }
    }
    ImageAsset::new(
        ImageExtent::new(size, size),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels,
    )
    .unwrap()
}

fn build_dome_normal_image() -> ImageAsset {
    // 64x64 RGBA8 Linear normal map representing a convex 2.5D dome:
    // Left half tilts left (-X), right half tilts right (+X), center points out (+Z).
    let size = 64u32;
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let u = (x as f32 + 0.5) / size as f32 * 2.0 - 1.0;
            let v = 1.0 - (y as f32 + 0.5) / size as f32 * 2.0;
            let nx = (u * 0.85).clamp(-0.9, 0.9);
            let ny = (v * 0.45).clamp(-0.6, 0.6);
            let nz = (1.0 - nx * nx - ny * ny).max(0.15).sqrt();
            pixels.extend_from_slice(&normal_to_rgba8(Vec3::new(nx, ny, nz)));
        }
    }
    ImageAsset::new(
        ImageExtent::new(size, size),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixels,
    )
    .unwrap()
}

fn build_flat_normal_image() -> ImageAsset {
    // 64x64 RGBA8 Linear flat +Z normal map (128, 128, 255) for negative-control comparison.
    let size = 64u32;
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for _ in 0..(size * size) {
        pixels.extend_from_slice(&[128, 128, 255, 255]);
    }
    ImageAsset::new(
        ImageExtent::new(size, size),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixels,
    )
    .unwrap()
}

fn build_lit_two_color_rig() -> RigData {
    RigData {
        canvas_width: 256,
        canvas_height: 256,
        pixels_per_unit: 1.0,
        origin_px: [0.0, 0.0],
        bones: vec![BoneData {
            name: "root".into(),
            parent: None,
            rest: LocalBonePose::IDENTITY,
            length: 100.0,
            inherit: InheritMode::Normal,
            parent_cage: None,
        }],
        slots: vec![SlotData {
            name: "emblem".into(),
            bone: 0,
            default_attachment: Some(0),
            color: [0.98, 0.86, 0.72, 1.0],
            dark_color: [0.16, 0.28, 0.58],
            blend: BlendMode::Normal,
            clip_scope: ClipScope::None,
        }],
        atlas_pages: vec![AtlasPageData {
            width: 64,
            height: 64,
            alpha_encoding: AlphaEncoding::Straight,
            has_normal: true,
        }],
        attachments: vec![AttachmentData::Region {
            name: "emblem_quad".into(),
            atlas_page: 0,
            normal_page: Some(0),
            uvs: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
            corners: [[-96.0, 96.0], [96.0, 96.0], [96.0, -96.0], [-96.0, -96.0]],
            sequence: None,
        }],
        params: Vec::new(),
        warp_cages: Vec::new(),
        warp_drivers: Vec::new(),
        blend_shapes: Vec::new(),
        constraints: Vec::new(),
        spring_chains: Vec::new(),
        clips: Vec::new(),
        mix_table: Default::default(),
        param_drivers: Vec::new(),
        skins: Vec::new(),
        clip_masks: Vec::new(),
    }
}

fn sample_pixel(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
    let idx = ((y * WIDTH + x) * 4) as usize;
    [
        pixels[idx],
        pixels[idx + 1],
        pixels[idx + 2],
        pixels[idx + 3],
    ]
}

fn luminance(px: [u8; 4]) -> f32 {
    0.2126 * f32::from(px[0]) + 0.7152 * f32::from(px[1]) + 0.0722 * f32::from(px[2])
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn beluga_lit_normal_two_color_gpu_readback() {
    let backend = match std::env::var("WGPU_BACKEND").as_deref() {
        Ok("dx12") => wgpu::Backends::DX12,
        _ if cfg!(target_os = "macos") => wgpu::Backends::METAL,
        _ => wgpu::Backends::VULKAN,
    };
    let gpu = OffscreenRunner::request_gpu(Some(backend), None)
        .expect("beluga_lit_normal_two_color_gpu_readback requires a native WGPU adapter");
    let info = gpu.adapter().get_info();
    eprintln!(
        "beluga_lit_normal_two_color_gpu_readback running on {:?} {}",
        info.backend, info.name
    );

    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
        BelugaPlugins,
    ))
    .unwrap();

    let world = app.world_mut().unwrap();
    world.insert_resource(FixedTime::from_hz(60.0).unwrap());
    world.insert_resource(LightingDefaults2d(Lighting2d {
        ambient: Color::rgb(0.14, 0.16, 0.22),
    }));

    let target = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(WIDTH, HEIGHT).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);

    world.spawn(
        Camera::default()
            .with_target(RenderTarget::Image(target.image()))
            .try_with_projection(CameraProjection::Orthographic {
                height: HEIGHT as f32,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap()
            .with_clear_color(CLEAR),
    );

    // Warm key light placed to the right (+X) so the dome's right half catches strong grazing light
    // while the left half tilts away into shadow.
    world.spawn((
        PointLight2d {
            color: Color::rgb(1.0, 0.94, 0.84),
            intensity: 2.2,
            radius: 360.0,
        },
        Transform::from_xyz(115.0, 28.0, 0.0),
    ));

    let rig_data = Arc::new(build_lit_two_color_rig());
    let albedo_handle = add_asset(world, build_albedo_image()).unwrap();
    let dome_normal_handle = add_asset(world, build_dome_normal_image()).unwrap();
    let flat_normal_handle = add_asset(world, build_flat_normal_image()).unwrap();

    let dome_asset = BelugaAsset::new(
        Arc::clone(&rig_data),
        vec![
            BelugaPageTextures::new(albedo_handle)
                .with_normal(AssetSlot::handle(dome_normal_handle)),
        ],
    )
    .unwrap();
    let flat_asset = BelugaAsset::new(
        Arc::clone(&rig_data),
        vec![
            BelugaPageTextures::new(albedo_handle)
                .with_normal(AssetSlot::handle(flat_normal_handle)),
        ],
    )
    .unwrap();

    let beluga_handle = nara_asset::allocate_anonymous_handle::<BelugaAsset>().unwrap();
    world
        .resource_mut::<Assets<BelugaAsset>>()
        .insert(beluga_handle, dome_asset);

    let sim =
        BelugaSim::with_handle(beluga_handle, world.resource::<Assets<BelugaAsset>>()).unwrap();
    let pres = BelugaPresentation::from_sim(&sim);
    world.spawn((sim, pres, Transform::default()));

    let mut runner = OffscreenRunner::new(
        gpu,
        app,
        Some(target),
        OffscreenRunnerConfig {
            warmup_frames: 2,
            ..Default::default()
        },
    )
    .unwrap();

    let mut dome_output = None;
    for _ in 0..4 {
        dome_output = Some(runner.step(Duration::from_millis(16)).unwrap());
    }
    let dome_output = dome_output.unwrap();
    let dome_pixels = runner.readback_primary(&dome_output).unwrap();

    // Opt-in PNG export via BELUGA_GPU_READBACK_OUT (zero filesystem writes during normal runs).
    if let Some(out_path) = std::env::var_os("BELUGA_GPU_READBACK_OUT").map(PathBuf::from) {
        if let Some(dir) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).unwrap();
        }
        runner.write_primary_png(&dome_output, &out_path).unwrap();
        eprintln!("Wrote Beluga GPU readback PNG to {}", out_path.display());
    }

    // 1. Corner pixel matches dark clear color.
    let corner = sample_pixel(&dome_pixels, 8, 8);
    let clear_u8 = CLEAR.to_srgb_u8();
    assert!(
        corner.iter().zip(clear_u8).all(|(a, b)| a.abs_diff(b) <= 3),
        "expected clear background at (8,8), got {corner:?} vs {clear_u8:?}"
    );

    // 2. Upper bright band: dome right side (facing the +X light) must be visibly brighter than left side.
    let dome_upper_left = sample_pixel(&dome_pixels, 100, 120);
    let dome_upper_right = sample_pixel(&dome_pixels, 220, 120);
    assert!(
        luminance(dome_upper_right) > luminance(dome_upper_left) + 25.0,
        "expected normal-mapped right side to be brighter than left side: left={dome_upper_left:?}, right={dome_upper_right:?}"
    );

    // 3. Lower dark band: two-color dark_color ([0.16, 0.28, 0.58]) must be clearly distinct from
    //    the clear background and visibly tinted cool blue (computed in i16 without u8 overflow).
    let lower_right = sample_pixel(&dome_pixels, 210, 200);
    let bg_delta: i16 = (0..3)
        .map(|c| (i16::from(lower_right[c]) - i16::from(clear_u8[c])).abs())
        .sum();
    assert!(
        bg_delta > 40,
        "expected lower dark band to be clearly distinct from clear background: pixel={lower_right:?}, clear={clear_u8:?}"
    );
    assert!(
        i16::from(lower_right[2]) > i16::from(lower_right[0]) + 15,
        "expected two-color dark_color blue tint in lower band, got {lower_right:?}"
    );

    // 4. Negative control: hot-reload ONLY the normal map to flat +Z (128, 128, 255) in the exact
    //    same scene & lighting. The left-side sample must become significantly brighter than under
    //    the left-tilted dome normal, proving normal mapping genuinely drives lighting rather than
    //    point-light distance falloff alone.
    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world
                    .resource_mut::<Assets<BelugaAsset>>()
                    .insert(beluga_handle, flat_asset);
            });
        })
        .unwrap();
    let mut flat_output = None;
    for _ in 0..2 {
        flat_output = Some(runner.step(Duration::from_millis(16)).unwrap());
    }
    let flat_pixels = runner.readback_primary(&flat_output.unwrap()).unwrap();
    let flat_upper_left = sample_pixel(&flat_pixels, 100, 120);
    assert!(
        luminance(flat_upper_left) > luminance(dome_upper_left) + 25.0,
        "expected flat-normal left sample to be brighter than dome-normal left sample: flat={flat_upper_left:?}, dome={dome_upper_left:?}"
    );

    runner.finish().unwrap();
}
