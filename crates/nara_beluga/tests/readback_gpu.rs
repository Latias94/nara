#![cfg(not(target_family = "wasm"))]
#![forbid(unsafe_code)]

use beluga_core::{
    AlphaEncoding, AtlasPageData, AttachmentData, BlendMode, BoneData, ClipData, ClipMaskData,
    ClipScope, Curve1D, CurveInterp, InheritMode, Keyframe, LocalBonePose, MixBlend, RigData,
    SlotData, TrackData,
};
use nara_app::{App, FixedTime};
use nara_asset::{
    AssetPlugin, AssetSlot, Assets, add_asset,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_beluga::{
    BelugaAsset, BelugaMaskSource, BelugaPageTextures, BelugaPlugins, BelugaPresentation, BelugaSim,
};
use nara_core::{Color, Vec3};
use nara_render_2d::{
    Camera, FlatViewPlugin,
    lighting::{Lighting2d, LightingDefaults2d, PointLight2d},
    sprite_render::SpriteRenderPlugin,
};
use nara_render_core::{
    Extent2d, PostProcessMode, RenderImage2d, RenderImagePacket, RenderImageTargets, RenderPlugin,
    RenderTarget, image::ImagePreparePlugin,
};
use nara_render_data::{CameraProjection, RenderLayers};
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
        state_machines: Vec::new(),
        sub_rig_anchors: Vec::new(),
        expressions: Vec::new(),
        glues: Vec::new(),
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

fn srgb_u8_to_linear(v: u8) -> f32 {
    let s = f32::from(v) / 255.0;
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb_u8(v: f32) -> u8 {
    let v = v.clamp(0.0, 1.0);
    let s = if v <= 0.0031308 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round().clamp(0.0, 255.0) as u8
}

fn solid_linear_rgba8_image(rgba: [u8; 4]) -> ImageAsset {
    let size = 16u32;
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for _ in 0..(size * size) {
        pixels.extend_from_slice(&rgba);
    }
    ImageAsset::new(
        ImageExtent::new(size, size),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixels,
    )
    .unwrap()
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn beluga_blend_and_alpha_matrix_4x2_gpu_readback() {
    let backend = match std::env::var("WGPU_BACKEND").as_deref() {
        Ok("dx12") => wgpu::Backends::DX12,
        _ if cfg!(target_os = "macos") => wgpu::Backends::METAL,
        _ => wgpu::Backends::VULKAN,
    };
    let gpu = OffscreenRunner::request_gpu(Some(backend), None)
        .expect("beluga_blend_and_alpha_matrix_4x2_gpu_readback requires a native WGPU adapter");
    let info = gpu.adapter().get_info();
    eprintln!(
        "beluga_blend_and_alpha_matrix_4x2_gpu_readback running on {:?} {}",
        info.backend, info.name
    );

    let bg_u8 = 128u8;
    let bg_lin = srgb_u8_to_linear(bg_u8);
    let bg_color = Color::rgb(bg_lin, bg_lin, bg_lin);

    // Distinct logical colors per row (alpha = 128/255 ≈ 0.502) so swapping or mis-binding
    // Straight vs Premultiplied pages fails immediately with large RGB deltas:
    // - Row 0 Straight RGBA8 Linear (warm coral [0.85, 0.35, 0.20]):       [217, 89,  51, 128]
    // - Row 1 Premultiplied RGBA8 Linear (cool teal [0.20, 0.75, 0.85]*a): [ 26, 96, 109, 128]
    let straight_rgba = [217u8, 89, 51, 128];
    let premul_rgba = [26u8, 96, 109, 128];

    let blend_modes = [
        BlendMode::Normal,
        BlendMode::Additive,
        BlendMode::Multiply,
        BlendMode::Screen,
    ];
    let col_centers_x = [-120.0_f32, -40.0, 40.0, 120.0];
    let row_centers_y = [50.0_f32, -50.0]; // row 0 = Straight (top), row 1 = Premultiplied (bottom)
    let half = 28.0_f32;

    let mut slots = Vec::with_capacity(8);
    let mut attachments = Vec::with_capacity(8);
    for (row, &cy) in row_centers_y.iter().enumerate() {
        for (col, (&blend, &cx)) in blend_modes.iter().zip(&col_centers_x).enumerate() {
            let idx = (row * 4 + col) as u16;
            slots.push(SlotData {
                name: format!("cell_{row}_{col}"),
                bone: 0,
                default_attachment: Some(idx),
                color: [1.0, 1.0, 1.0, 1.0],
                dark_color: [0.0, 0.0, 0.0],
                blend,
                clip_scope: ClipScope::None,
            });
            attachments.push(AttachmentData::Region {
                name: format!("quad_{row}_{col}"),
                atlas_page: row as u16,
                normal_page: None,
                uvs: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
                corners: [
                    [cx - half, cy + half],
                    [cx + half, cy + half],
                    [cx + half, cy - half],
                    [cx - half, cy - half],
                ],
                sequence: None,
            });
        }
    }

    let rig_data = Arc::new(RigData {
        canvas_width: WIDTH,
        canvas_height: HEIGHT,
        pixels_per_unit: 1.0,
        origin_px: [0.0, 0.0],
        bones: vec![BoneData {
            name: "root".into(),
            parent: None,
            rest: LocalBonePose::IDENTITY,
            length: 1.0,
            inherit: InheritMode::Normal,
            parent_cage: None,
        }],
        slots,
        atlas_pages: vec![
            AtlasPageData {
                width: 16,
                height: 16,
                alpha_encoding: AlphaEncoding::Straight,
                has_normal: false,
            },
            AtlasPageData {
                width: 16,
                height: 16,
                alpha_encoding: AlphaEncoding::Premultiplied,
                has_normal: false,
            },
        ],
        attachments,
        ..RigData::default()
    });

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
            .with_clear_color(bg_color),
    );

    let straight_handle = add_asset(world, solid_linear_rgba8_image(straight_rgba)).unwrap();
    let premul_handle = add_asset(world, solid_linear_rgba8_image(premul_rgba)).unwrap();

    let asset = BelugaAsset::new(
        rig_data,
        vec![
            BelugaPageTextures::new(straight_handle),
            BelugaPageTextures::new(premul_handle),
        ],
    )
    .unwrap();

    let sim = BelugaSim::new(asset);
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

    let mut output = None;
    for _ in 0..3 {
        output = Some(runner.step(Duration::from_millis(16)).unwrap());
    }
    let output = output.unwrap();
    let pixels = runner.readback_primary(&output).unwrap();

    if let Some(out_path) = std::env::var_os("BELUGA_GPU_READBACK_4X2_OUT").map(PathBuf::from) {
        if let Some(dir) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).unwrap();
        }
        runner.write_primary_png(&output, &out_path).unwrap();
        eprintln!(
            "Wrote Beluga 4x2 GPU readback PNG to {}",
            out_path.display()
        );
    }

    // Verify clear background matches mid-gray [128, 128, 128].
    let corner = sample_pixel(&pixels, 8, 8);
    assert!(
        corner[..3].iter().all(|&c| c.abs_diff(bg_u8) <= 3),
        "expected mid-gray background [128, 128, 128] at (8,8), got {corner:?}"
    );

    // Verify all 8 cells (4 BlendModes × 2 AlphaEncodings) against exact analytical formulas.
    for (row, &cy) in row_centers_y.iter().enumerate() {
        let encoding = if row == 0 {
            AlphaEncoding::Straight
        } else {
            AlphaEncoding::Premultiplied
        };
        let (src_rgb, src_a) = match encoding {
            AlphaEncoding::Straight => {
                let a = f32::from(straight_rgba[3]) / 255.0;
                (
                    [
                        f32::from(straight_rgba[0]) / 255.0 * a,
                        f32::from(straight_rgba[1]) / 255.0 * a,
                        f32::from(straight_rgba[2]) / 255.0 * a,
                    ],
                    a,
                )
            }
            AlphaEncoding::Premultiplied => (
                [
                    f32::from(premul_rgba[0]) / 255.0,
                    f32::from(premul_rgba[1]) / 255.0,
                    f32::from(premul_rgba[2]) / 255.0,
                ],
                f32::from(premul_rgba[3]) / 255.0,
            ),
        };

        let sy = (HEIGHT as f32 * 0.5 - cy).round() as u32;
        for (&blend, &cx) in blend_modes.iter().zip(&col_centers_x) {
            let sx = (WIDTH as f32 * 0.5 + cx).round() as u32;
            let actual = sample_pixel(&pixels, sx, sy);
            let expected: [u8; 3] = std::array::from_fn(|c| {
                let s = src_rgb[c];
                let d = bg_lin;
                let out_lin = match blend {
                    BlendMode::Normal => s + d * (1.0 - src_a),
                    BlendMode::Additive => (s + d).min(1.0),
                    BlendMode::Multiply => s * d + d * (1.0 - src_a),
                    BlendMode::Screen => s + d * (1.0 - s),
                };
                linear_to_srgb_u8(out_lin)
            });

            for c in 0..3 {
                assert!(
                    actual[c].abs_diff(expected[c]) <= 6,
                    "blend={blend:?} alpha={encoding:?} at ({sx},{sy}) channel {c}: actual={actual:?} expected={expected:?}"
                );
            }
        }
    }

    runner.finish().unwrap();
}

fn build_smooth_circle_mask_image(size: u32) -> ImageAsset {
    // 128x128 RGBA8 Linear mask:
    // - r <= 0.22 -> alpha 1.0 (255)
    // - 0.22 < r < 0.42 -> smooth linear ramp (at r = 0.32, alpha ~= 0.5)
    // - r >= 0.42 -> alpha 0.0 (0)
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        let v = (y as f32 + 0.5) / size as f32;
        for x in 0..size {
            let u = (x as f32 + 0.5) / size as f32;
            let r = (u - 0.5).hypot(v - 0.5);
            let alpha = if r <= 0.22 {
                1.0
            } else if r >= 0.42 {
                0.0
            } else {
                (0.42 - r) / (0.42 - 0.22)
            };
            let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
            pixels.extend_from_slice(&[255, 255, 255, a]);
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

fn build_vertical_gradient_mask_image(size: u32) -> ImageAsset {
    // RGBA8 Linear mask: top row (v = 0) has alpha 1.0 (255), bottom row (v = 1) has alpha 0.0.
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        let v = (y as f32 + 0.5) / size as f32;
        let a = ((1.0 - v).clamp(0.0, 1.0) * 255.0).round() as u8;
        for _ in 0..size {
            pixels.extend_from_slice(&[255, 255, 255, a]);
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

#[test]
#[ignore = "requires a native WGPU adapter"]
fn beluga_tier_c_gpu_clipping_mask_readback() {
    let backend = match std::env::var("WGPU_BACKEND").as_deref() {
        Ok("dx12") => wgpu::Backends::DX12,
        _ if cfg!(target_os = "macos") => wgpu::Backends::METAL,
        _ => wgpu::Backends::VULKAN,
    };
    let gpu = OffscreenRunner::request_gpu(Some(backend), None)
        .expect("beluga_tier_c_gpu_clipping_mask_readback requires a native WGPU adapter");
    let info = gpu.adapter().get_info();
    eprintln!(
        "beluga_tier_c_gpu_clipping_mask_readback running on {:?} {}",
        info.backend, info.name
    );

    let bg_lin = [0.05_f32, 0.08_f32, 0.14_f32];
    let bg_color = Color::rgb(bg_lin[0], bg_lin[1], bg_lin[2]);
    let fg_rgba = [240_u8, 96_u8, 48_u8, 255_u8];
    let fg_lin = [
        f32::from(fg_rgba[0]) / 255.0,
        f32::from(fg_rgba[1]) / 255.0,
        f32::from(fg_rgba[2]) / 255.0,
    ];

    let quad_size = 128.0_f32;
    let half = quad_size * 0.5;
    let left_cx = -76.0_f32;
    let right_cx = 76.0_f32;
    let top_cy = 76.0_f32;
    let bot_cy = -76.0_f32;

    let make_quad = |name: &str, cx: f32, cy: f32| AttachmentData::Region {
        name: name.into(),
        atlas_page: 0,
        normal_page: None,
        uvs: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
        corners: [
            [cx - half, cy + half],
            [cx + half, cy + half],
            [cx + half, cy - half],
            [cx - half, cy - half],
        ],
        sequence: None,
    };

    let rig_data = Arc::new(RigData {
        canvas_width: WIDTH,
        canvas_height: HEIGHT,
        pixels_per_unit: 1.0,
        origin_px: [0.0, 0.0],
        bones: vec![BoneData {
            name: "root".into(),
            parent: None,
            rest: LocalBonePose::IDENTITY,
            length: 1.0,
            inherit: InheritMode::Normal,
            parent_cage: None,
        }],
        slots: vec![
            // Top row: UV-space smooth circular mask (mask_id = 0).
            SlotData {
                name: "masked_normal".into(),
                bone: 0,
                default_attachment: Some(0),
                color: [1.0, 1.0, 1.0, 1.0],
                dark_color: [0.0, 0.0, 0.0],
                blend: BlendMode::Normal,
                clip_scope: ClipScope::MaskedDraw {
                    mask_id: 0,
                    invert: false,
                },
            },
            SlotData {
                name: "masked_inverted".into(),
                bone: 0,
                default_attachment: Some(1),
                color: [1.0, 1.0, 1.0, 1.0],
                dark_color: [0.0, 0.0, 0.0],
                blend: BlendMode::Normal,
                clip_scope: ClipScope::MaskedDraw {
                    mask_id: 0,
                    invert: true,
                },
            },
            // Bottom row: asymmetric entity-local `mask_uv_bounds` vertical gradient mask.
            SlotData {
                name: "bounded_normal".into(),
                bone: 0,
                default_attachment: Some(2),
                color: [1.0, 1.0, 1.0, 1.0],
                dark_color: [0.0, 0.0, 0.0],
                blend: BlendMode::Normal,
                clip_scope: ClipScope::MaskedDraw {
                    mask_id: 1,
                    invert: false,
                },
            },
            SlotData {
                name: "bounded_inverted".into(),
                bone: 0,
                default_attachment: Some(3),
                color: [1.0, 1.0, 1.0, 1.0],
                dark_color: [0.0, 0.0, 0.0],
                blend: BlendMode::Normal,
                clip_scope: ClipScope::MaskedDraw {
                    mask_id: 2,
                    invert: true,
                },
            },
        ],
        atlas_pages: vec![AtlasPageData {
            width: 16,
            height: 16,
            alpha_encoding: AlphaEncoding::Straight,
            has_normal: false,
        }],
        attachments: vec![
            make_quad("top_left_quad", left_cx, top_cy),
            make_quad("top_right_quad", right_cx, top_cy),
            make_quad("bot_left_quad", left_cx, bot_cy),
            make_quad("bot_right_quad", right_cx, bot_cy),
        ],
        ..RigData::default()
    });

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
            .with_clear_color(bg_color),
    );

    let albedo_handle = add_asset(world, solid_linear_rgba8_image(fg_rgba)).unwrap();
    let circle_mask_handle = add_asset(world, build_smooth_circle_mask_image(128)).unwrap();
    let grad_mask_handle = add_asset(world, build_vertical_gradient_mask_image(64)).unwrap();

    // Asymmetric entity-local sub-boxes inside each 128x128 bottom quad:
    // x in [cx - 10, cx + 50], y in [bot_cy - 20, bot_cy + 40] (span 60x60).
    let left_bounds = [left_cx - 10.0, bot_cy - 20.0, left_cx + 50.0, bot_cy + 40.0];
    let right_bounds = [
        right_cx - 10.0,
        bot_cy - 20.0,
        right_cx + 50.0,
        bot_cy + 40.0,
    ];

    let asset = BelugaAsset::new(rig_data, vec![BelugaPageTextures::new(albedo_handle)])
        .unwrap()
        .with_mask_texture(0, circle_mask_handle)
        .with_mask_texture_bounds(1, grad_mask_handle, left_bounds)
        .with_mask_texture_bounds(2, grad_mask_handle, right_bounds);

    let sim = BelugaSim::new(asset);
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

    let mut output = None;
    for _ in 0..3 {
        output = Some(runner.step(Duration::from_millis(16)).unwrap());
    }
    let output = output.unwrap();
    let pixels = runner.readback_primary(&output).unwrap();

    if let Some(out_path) = std::env::var_os("BELUGA_GPU_READBACK_MASK_OUT").map(PathBuf::from) {
        if let Some(dir) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).unwrap();
        }
        runner.write_primary_png(&output, &out_path).unwrap();
        eprintln!(
            "Wrote Beluga Tier C clipping mask GPU readback PNG to {}",
            out_path.display()
        );
    }

    let expected_blend = |cov: f32| -> [u8; 3] {
        std::array::from_fn(|c| linear_to_srgb_u8(fg_lin[c] * cov + bg_lin[c] * (1.0 - cov)))
    };
    let full_fg = expected_blend(1.0);
    let half_fg = expected_blend(0.5);
    let pure_bg = expected_blend(0.0);

    let world_to_px = |wx: f32, wy: f32| -> (u32, u32) {
        (
            (WIDTH as f32 * 0.5 + wx).round() as u32,
            (HEIGHT as f32 * 0.5 - wy).round() as u32,
        )
    };
    let assert_px = |label: &str, wx: f32, wy: f32, expected: [u8; 3], tol: u8| {
        let (sx, sy) = world_to_px(wx, wy);
        let actual = sample_pixel(&pixels, sx, sy);
        for c in 0..3 {
            assert!(
                actual[c].abs_diff(expected[c]) <= tol,
                "{label} at ({sx},{sy}) ch {c}: actual={actual:?} expected={expected:?} (tol={tol})"
            );
        }
    };

    // Top-left quad (UV-space circular mask, invert = false):
    assert_px(
        "top-left center (invert=false)",
        left_cx,
        top_cy,
        full_fg,
        6,
    );
    assert_px(
        "top-left edge 50% (invert=false)",
        left_cx + 41.0,
        top_cy,
        half_fg,
        10,
    );
    assert_px(
        "top-left outer corner (invert=false)",
        left_cx + 56.0,
        top_cy + 56.0,
        pure_bg,
        6,
    );

    // Top-right quad (UV-space circular mask, invert = true):
    assert_px(
        "top-right center (invert=true)",
        right_cx,
        top_cy,
        pure_bg,
        6,
    );
    assert_px(
        "top-right edge 50% (invert=true)",
        right_cx + 41.0,
        top_cy,
        half_fg,
        10,
    );
    assert_px(
        "top-right outer corner (invert=true)",
        right_cx + 56.0,
        top_cy + 56.0,
        full_fg,
        6,
    );

    // Bottom-left quad (asymmetric entity-local mask_uv_bounds, invert = false):
    // - Out-of-bounds left of sub-box (x = left_cx - 40 < left_cx - 10): mask alpha 0.0 -> pure_bg.
    assert_px(
        "bot-left out-of-bounds (invert=false)",
        left_cx - 40.0,
        bot_cy + 10.0,
        pure_bg,
        6,
    );
    // - Top of sub-box (y = bot_cy + 36 -> v = 4/60 ~= 0.067 -> alpha ~= 0.933): near-full fg.
    assert_px(
        "bot-left top of sub-box (Y-up -> v near 0)",
        left_cx + 20.0,
        bot_cy + 36.0,
        expected_blend(56.0 / 60.0),
        10,
    );
    // - Bottom of sub-box (y = bot_cy - 16 -> v = 56/60 ~= 0.933 -> alpha ~= 0.067): near-bg.
    assert_px(
        "bot-left bottom of sub-box (Y-up -> v near 1)",
        left_cx + 20.0,
        bot_cy - 16.0,
        expected_blend(4.0 / 60.0),
        10,
    );

    // Bottom-right quad (asymmetric entity-local mask_uv_bounds, invert = true):
    // - Out-of-bounds left of sub-box: 1.0 - 0.0 = 1.0 -> full_fg.
    assert_px(
        "bot-right out-of-bounds (invert=true)",
        right_cx - 40.0,
        bot_cy + 10.0,
        full_fg,
        6,
    );
    // - Top of sub-box (alpha ~= 0.933 -> inverted ~= 0.067): near-bg.
    assert_px(
        "bot-right top of sub-box (invert=true)",
        right_cx + 20.0,
        bot_cy + 36.0,
        expected_blend(4.0 / 60.0),
        10,
    );
    // - Bottom of sub-box (alpha ~= 0.067 -> inverted ~= 0.933): near-full fg.
    assert_px(
        "bot-right bottom of sub-box (invert=true)",
        right_cx + 20.0,
        bot_cy - 16.0,
        expected_blend(56.0 / 60.0),
        10,
    );

    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn beluga_dynamic_moving_mask_source_gpu_readback() {
    let backend = match std::env::var("WGPU_BACKEND").as_deref() {
        Ok("dx12") => wgpu::Backends::DX12,
        _ if cfg!(target_os = "macos") => wgpu::Backends::METAL,
        _ => wgpu::Backends::VULKAN,
    };
    let gpu = OffscreenRunner::request_gpu(Some(backend), None)
        .expect("beluga_dynamic_moving_mask_source_gpu_readback requires a native WGPU adapter");
    let info = gpu.adapter().get_info();
    eprintln!(
        "beluga_dynamic_moving_mask_source_gpu_readback running on {:?} {}",
        info.backend, info.name
    );

    let bg_lin = [0.05_f32, 0.08_f32, 0.14_f32];
    let bg_color = Color::rgb(bg_lin[0], bg_lin[1], bg_lin[2]);
    let white_rgba = [255_u8, 255_u8, 255_u8, 255_u8];
    let orange_rgba = [245_u8, 112_u8, 32_u8, 255_u8];
    let orange_lin = [
        f32::from(orange_rgba[0]) / 255.0,
        f32::from(orange_rgba[1]) / 255.0,
        f32::from(orange_rgba[2]) / 255.0,
    ];

    // Bone 0 ("mask_mover") starts at x = -40 (Frame A) and translates +80 to x = +40 (Frame B)
    // when clip 0 ("move_right") is active.
    // Slot 0 ("mask_src") is bound to bone 0 as a 56x56 white quad and declared as mask_id = 0's
    // dynamic source_slots.
    // Slot 1 ("masked_fill") is a full-width orange quad on root (bone 1) clipped by mask_id = 0.
    let rig_data = Arc::new(RigData {
        canvas_width: WIDTH,
        canvas_height: HEIGHT,
        pixels_per_unit: 1.0,
        origin_px: [0.0, 0.0],
        bones: vec![
            BoneData {
                name: "mask_mover".into(),
                parent: None,
                rest: LocalBonePose {
                    x: -40.0,
                    y: 0.0,
                    ..LocalBonePose::IDENTITY
                },
                length: 1.0,
                inherit: InheritMode::Normal,
                parent_cage: None,
            },
            BoneData {
                name: "root".into(),
                parent: None,
                rest: LocalBonePose::IDENTITY,
                length: 1.0,
                inherit: InheritMode::Normal,
                parent_cage: None,
            },
        ],
        slots: vec![
            SlotData {
                name: "mask_src".into(),
                bone: 0,
                default_attachment: Some(0),
                color: [1.0, 1.0, 1.0, 1.0],
                dark_color: [0.0, 0.0, 0.0],
                blend: BlendMode::Normal,
                clip_scope: ClipScope::None,
            },
            SlotData {
                name: "masked_fill".into(),
                bone: 1,
                default_attachment: Some(1),
                color: [1.0, 1.0, 1.0, 1.0],
                dark_color: [0.0, 0.0, 0.0],
                blend: BlendMode::Normal,
                clip_scope: ClipScope::MaskedDraw {
                    mask_id: 0,
                    invert: false,
                },
            },
        ],
        atlas_pages: vec![
            AtlasPageData {
                width: 16,
                height: 16,
                alpha_encoding: AlphaEncoding::Straight,
                has_normal: false,
            },
            AtlasPageData {
                width: 16,
                height: 16,
                alpha_encoding: AlphaEncoding::Straight,
                has_normal: false,
            },
        ],
        attachments: vec![
            AttachmentData::Region {
                name: "mask_quad".into(),
                atlas_page: 0,
                normal_page: None,
                uvs: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
                corners: [[-68.0, 40.0], [-12.0, 40.0], [-12.0, -16.0], [-68.0, -16.0]],
                sequence: None,
            },
            AttachmentData::Region {
                name: "fill_quad".into(),
                atlas_page: 1,
                normal_page: None,
                uvs: [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
                corners: [
                    [-120.0, 60.0],
                    [120.0, 60.0],
                    [120.0, -60.0],
                    [-120.0, -60.0],
                ],
                sequence: None,
            },
        ],
        clips: vec![ClipData {
            name: "move_right".into(),
            duration: 0.1,
            tracks: vec![TrackData::BoneTranslateX {
                bone: 0,
                curve: Curve1D {
                    keys: vec![Keyframe {
                        time: 0.0,
                        value: 80.0,
                        interp: CurveInterp::Linear,
                    }],
                },
            }],
            events: Vec::new(),
        }],
        clip_masks: vec![ClipMaskData {
            mask_id: 0,
            source_slots: vec![0],
            invert: false,
            isolated_group: false,
        }],
        ..RigData::default()
    });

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
    app.init_resource::<RenderImageTargets>().unwrap();

    let world = app.world_mut().unwrap();
    world.insert_resource(FixedTime::from_hz(60.0).unwrap());

    let main_target = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(WIDTH, HEIGHT).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);

    let mask_target = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(WIDTH, HEIGHT).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    world
        .resource_mut::<RenderImageTargets>()
        .insert(mask_target);

    let mask_layer = RenderLayers::layer(1);

    // Offscreen mask camera renders BelugaMaskSource into `mask_target` with transparent clear.
    world.spawn(
        Camera::default()
            .with_target(RenderTarget::Image(mask_target.image()))
            .with_render_layers(mask_layer)
            .with_order(-10)
            .try_with_projection(CameraProjection::Orthographic {
                height: HEIGHT as f32,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap()
            .with_clear_color(Color::rgba(0.0, 0.0, 0.0, 0.0)),
    );

    // Main camera renders the masked rig on the default layer (layer 0).
    world.spawn(
        Camera::default()
            .with_target(RenderTarget::Image(main_target.image()))
            .try_with_projection(CameraProjection::Orthographic {
                height: HEIGHT as f32,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap()
            .with_clear_color(bg_color),
    );

    let white_handle = add_asset(world, solid_linear_rgba8_image(white_rgba)).unwrap();
    let orange_handle = add_asset(world, solid_linear_rgba8_image(orange_rgba)).unwrap();

    let half_w = WIDTH as f32 * 0.5;
    let half_h = HEIGHT as f32 * 0.5;
    let mask_bounds = [-half_w, -half_h, half_w, half_h];
    let asset = BelugaAsset::new(
        rig_data,
        vec![
            BelugaPageTextures::new(white_handle),
            BelugaPageTextures::new(orange_handle),
        ],
    )
    .unwrap()
    .with_dynamic_mask_rt(0, mask_target.image(), mask_bounds);

    let sim = BelugaSim::new(asset);
    let pres = BelugaPresentation::from_sim(&sim);
    let owner = world.spawn((sim, pres, Transform::default())).id();
    world.spawn((
        BelugaMaskSource::new(owner, 0),
        mask_layer,
        Transform::default(),
    ));

    let mut runner = OffscreenRunner::new(
        gpu,
        app,
        Some(main_target),
        OffscreenRunnerConfig {
            warmup_frames: 2,
            ..Default::default()
        },
    )
    .unwrap();

    let expected_orange: [u8; 3] = std::array::from_fn(|c| linear_to_srgb_u8(orange_lin[c]));
    let expected_bg: [u8; 3] = std::array::from_fn(|c| linear_to_srgb_u8(bg_lin[c]));
    let world_to_px = |wx: f32, wy: f32| -> (u32, u32) {
        (
            (WIDTH as f32 * 0.5 + wx).round() as u32,
            (HEIGHT as f32 * 0.5 - wy).round() as u32,
        )
    };
    let assert_px = |pixels: &[u8], label: &str, wx: f32, wy: f32, expected: [u8; 3]| {
        let (sx, sy) = world_to_px(wx, wy);
        let actual = sample_pixel(pixels, sx, sy);
        for c in 0..3 {
            assert!(
                actual[c].abs_diff(expected[c]) <= 6,
                "{label} at ({sx},{sy}) ch {c}: actual={actual:?} expected={expected:?}"
            );
        }
    };

    // Frame A: bone 0 at x = -40, mask quad shifted +12 Y (y in [-16, +40]):
    // (-40, +30) is bright orange, (-40, -30) is background (strictly verifying Y-flip),
    // and (+40, +30) is background.
    let mut output_a = None;
    for _ in 0..3 {
        output_a = Some(runner.step(Duration::from_millis(16)).unwrap());
    }
    let output_a = output_a.unwrap();
    let pixels_a = runner.readback_primary(&output_a).unwrap();
    assert_px(
        &pixels_a,
        "Frame A left-upper (-40, +30) masked orange",
        -40.0,
        30.0,
        expected_orange,
    );
    assert_px(
        &pixels_a,
        "Frame A left-lower (-40, -30) background (Y-flip check)",
        -40.0,
        -30.0,
        expected_bg,
    );
    assert_px(
        &pixels_a,
        "Frame A right-upper (+40, +30) background",
        40.0,
        30.0,
        expected_bg,
    );

    // Frame B: activate clip 0 to translate bone 0 to x = +40 and advance a SINGLE 17ms frame
    // to prove zero-lag single-frame live sync!
    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.get_mut::<BelugaSim>(owner).unwrap().set_clip(
                    0,
                    0,
                    true,
                    0.0,
                    MixBlend::First,
                );
            });
        })
        .unwrap();

    let output_b = runner.step(Duration::from_millis(17)).unwrap();
    let pixels_b = runner.readback_primary(&output_b).unwrap();

    if let Some(out_path) =
        std::env::var_os("BELUGA_GPU_READBACK_MOVING_MASK_OUT").map(PathBuf::from)
    {
        if let Some(dir) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).unwrap();
        }
        runner.write_primary_png(&output_b, &out_path).unwrap();
        eprintln!(
            "Wrote Beluga dynamic moving mask GPU readback PNG to {}",
            out_path.display()
        );
    }

    assert_px(
        &pixels_b,
        "Frame B left-upper (-40, +30) now background",
        -40.0,
        30.0,
        expected_bg,
    );
    assert_px(
        &pixels_b,
        "Frame B right-upper (+40, +30) now masked orange",
        40.0,
        30.0,
        expected_orange,
    );
    assert_px(
        &pixels_b,
        "Frame B right-lower (+40, -30) background (Y-flip check)",
        40.0,
        -30.0,
        expected_bg,
    );

    runner.finish().unwrap();
}
