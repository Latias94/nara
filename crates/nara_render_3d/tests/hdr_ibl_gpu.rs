#![cfg(all(feature = "wgpu", not(target_family = "wasm")))]

use std::{
    f32::consts::{PI, TAU},
    sync::Arc,
    time::Duration,
};

use nara_asset::{
    AssetProductRef, AssetServer, Assets,
    image::{
        ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, NimgCompression, NimgEncodeOptions,
        f16_to_f32, f32_to_f16,
    },
    model::{Material3dAsset, Material3dDescriptor},
};
use nara_core::{Color, Vec3, camera::rh::view::look_to_mat4};
use nara_ecs::World;
use nara_render_3d::{
    Camera, CameraProjection, EnvironmentMap, Gpu3dPass, Mesh3d, StandardMaterial, geometry,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderLayerMask, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{FrameReadback, GpuContext, RenderInput, Renderer, post_process::HdrSettings},
};
use nara_scene::{
    components::{EnvironmentMapSource, ReflectionProbe3dSource},
    spatial::{GlobalTransform, Transform},
};

const WIDTH: u32 = 512;
const HEIGHT: u32 = 288;

/// Encodes and decodes a linear RGB triplet through Radiance RGBE (`.hdr`) shared-exponent
/// quantization so the test exercises real Radiance RGBE dynamic range & precision.
fn quantize_radiance_rgbe(rgb: [f32; 3]) -> [f32; 3] {
    let max_c = rgb[0].max(rgb[1]).max(rgb[2]);
    if max_c < 1e-32 {
        return [0.0; 3];
    }
    let exp = (max_c.log2().floor() as i32) + 1;
    let scale = 2.0_f32.powi(-exp) * 256.0;
    let encoded_e = (exp + 128).clamp(0, 255) as u8;
    let enc = [
        (rgb[0] * scale).clamp(0.0, 255.0) as u8,
        (rgb[1] * scale).clamp(0.0, 255.0) as u8,
        (rgb[2] * scale).clamp(0.0, 255.0) as u8,
    ];
    let decode_scale = 2.0_f32.powi(i32::from(encoded_e) - 128 - 8);
    [
        f32::from(enc[0]) * decode_scale,
        f32::from(enc[1]) * decode_scale,
        f32::from(enc[2]) * decode_scale,
    ]
}

fn equirect_direction(u: f32, v: f32) -> Vec3 {
    let phi = (u - 0.5) * TAU;
    let theta = v * PI;
    let sin_theta = theta.sin();
    Vec3::new(sin_theta * phi.cos(), theta.cos(), sin_theta * phi.sin()).normalize()
}

/// Builds a synthetic 2:1 asymmetric HDR panorama with a bright directional sun (`radiance = 12.0`)
/// on the upper-right (`+X, +Y, -Z`) and dim cool sky (`~0.2`) on the opposite side.
fn build_asymmetric_camera_hdr_nimg(width: u32, height: u32) -> ImageAsset {
    let sun_dir = Vec3::new(0.62, 0.30, -0.73).normalize();
    let mut pixels = Vec::with_capacity((width * height) as usize * 8);
    for y in 0..height {
        let v = (y as f32 + 0.5) / height as f32;
        for x in 0..width {
            let u = (x as f32 + 0.5) / width as f32;
            let dir = equirect_direction(u, v);
            let sun_cos = dir.dot(sun_dir).max(0.0);
            let sky = if dir.y >= 0.0 {
                let t = dir.y.powf(0.5);
                let horizon = Vec3::new(0.18, 0.22, 0.28);
                let zenith = Vec3::new(0.08, 0.14, 0.26);
                horizon.lerp(zenith, t)
            } else {
                Vec3::new(0.04, 0.05, 0.06)
            };
            // Broad warm sun lobe + blazing 12.0 core so both skybox and diffuse/specular IBL
            // carry unambiguous > 1.0 linear HDR energy and strong left-vs-right asymmetry.
            let disk = if sun_cos > 0.965 {
                Vec3::new(12.0, 8.5, 3.0)
            } else {
                Vec3::new(5.5, 3.4, 1.1) * sun_cos.powf(18.0)
            };
            let rgb = quantize_radiance_rgbe((sky + disk).to_array());
            for lane in [rgb[0], rgb[1], rgb[2], 1.0] {
                pixels.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
            }
        }
    }
    let raw = ImageAsset::new(
        ImageExtent::new(width, height),
        ImageFormat::Rgba16Float,
        ImageColorSpace::Linear,
        pixels,
    )
    .unwrap();
    let cooked = raw
        .encode_cooked_with(NimgEncodeOptions {
            compression: NimgCompression::Lz4,
            ..Default::default()
        })
        .unwrap();
    ImageAsset::from_cooked(&cooked).unwrap()
}

/// Builds a distinct synthetic 2:1 EXR-precision HDR panorama (bright cyan-blue HDR studio panel
/// `[2.0, 9.0, 14.0]` facing the camera) for the local `ReflectionProbe3dSource`.
fn build_probe_exr_hdr_nimg(width: u32, height: u32) -> ImageAsset {
    let panel_dir = Vec3::new(0.0, 0.15, 0.98).normalize();
    let mut pixels = Vec::with_capacity((width * height) as usize * 8);
    for y in 0..height {
        let v = (y as f32 + 0.5) / height as f32;
        for x in 0..width {
            let u = (x as f32 + 0.5) / width as f32;
            let dir = equirect_direction(u, v);
            let lobe = dir.dot(panel_dir).max(0.0);
            let rgb = if lobe > 0.65 {
                [2.0_f32, 9.0, 14.0]
            } else {
                [0.08, 0.16, 0.22]
            };
            for lane in [rgb[0], rgb[1], rgb[2], 1.0] {
                pixels.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
            }
        }
    }
    let raw = ImageAsset::new(
        ImageExtent::new(width, height),
        ImageFormat::Rgba16Float,
        ImageColorSpace::Linear,
        pixels,
    )
    .unwrap();
    let cooked = raw
        .encode_cooked_with(NimgEncodeOptions {
            compression: NimgCompression::Zstd,
            ..Default::default()
        })
        .unwrap();
    ImageAsset::from_cooked(&cooked).unwrap()
}

fn decode_rgba16f_readback(raw: &[u8]) -> Vec<[f32; 4]> {
    raw.as_chunks::<8>()
        .0
        .iter()
        .map(|px| {
            [
                f16_to_f32(u16::from_le_bytes([px[0], px[1]])),
                f16_to_f32(u16::from_le_bytes([px[2], px[3]])),
                f16_to_f32(u16::from_le_bytes([px[4], px[5]])),
                f16_to_f32(u16::from_le_bytes([px[6], px[7]])),
            ]
        })
        .collect()
}

fn aces_tonemap_to_srgb_rgba8(hdr: &[[f32; 4]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(hdr.len() * 4);
    let aces = |x: f32| {
        let x = x.max(0.0);
        let a = 2.51;
        let b = 0.03;
        let c = 2.43;
        let d = 0.59;
        let e = 0.14;
        ((x * (a * x + b)) / (x * (c * x + d) + e)).clamp(0.0, 1.0)
    };
    let srgb = |linear: f32| {
        let v = if linear <= 0.003_130_8 {
            linear * 12.92
        } else {
            1.055 * linear.powf(1.0 / 2.4) - 0.055
        };
        (v.clamp(0.0, 1.0) * 255.0).round() as u8
    };
    for &[r, g, b, _a] in hdr {
        // Apply slight exposure (-0.6 EV) so the 12.0 sun disk stays clearly distinguishable
        // from the bright glow while dim sky & shadow side remain crisp.
        let exposure = 0.65;
        out.push(srgb(aces(r * exposure)));
        out.push(srgb(aces(g * exposure)));
        out.push(srgb(aces(b * exposure)));
        out.push(255);
    }
    out
}

fn region_stats(
    pixels: &[[f32; 4]],
    width: u32,
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
) -> ([f32; 3], [f32; 3]) {
    let mut max_rgb = [0.0_f32; 3];
    let mut sum_rgb = [0.0_f32; 3];
    let mut count = 0u32;
    for y in y0..y1 {
        for x in x0..x1 {
            let px = pixels[(y * width + x) as usize];
            for c in 0..3 {
                assert!(px[c].is_finite(), "non-finite pixel at ({x},{y}): {px:?}");
                max_rgb[c] = max_rgb[c].max(px[c]);
                sum_rgb[c] += px[c];
            }
            count += 1;
        }
    }
    let mean = sum_rgb.map(|s| s / count.max(1) as f32);
    (mean, max_rgb)
}

#[test]
#[ignore = "gpu"]
fn hdr_nimg_ibl_skybox_and_reflection_probe_preserve_linear_radiance_and_zero_steady_allocs() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let info = gpu.adapter().get_info();
    println!("Backend: {:?} | Adapter: {}", info.backend, info.name);

    let camera_hdr = build_asymmetric_camera_hdr_nimg(256, 128);
    let probe_hdr = build_probe_exr_hdr_nimg(128, 64);
    assert!(EnvironmentMap::is_valid_image(&camera_hdr));
    assert!(EnvironmentMap::is_valid_image(&probe_hdr));

    let cam_ref = AssetProductRef::primary("0193a100-1111-7000-8000-000000000901".parse().unwrap());
    let probe_ref =
        AssetProductRef::primary("0193a100-1111-7000-8000-000000000902".parse().unwrap());

    let mut world = World::new();
    let mut server = AssetServer::default();
    let mut assets = Assets::default();
    let cam_handle = server.reserve_product(cam_ref).unwrap();
    let probe_handle = server.reserve_product(probe_ref).unwrap();
    assets.insert(cam_handle, camera_hdr);
    assets.insert(probe_handle, probe_hdr);
    world.insert_resource(server);
    world.insert_resource(assets);

    // Camera with cooked EnvironmentMapSource + HdrSettings::linear() (no tonemap, raw linear HDR!).
    let camera = world
        .spawn((
            HdrSettings::linear(),
            Camera::pbr_3d(),
            EnvironmentMapSource { image: cam_ref },
        ))
        .id();

    let sphere_mesh = geometry::icosphere(0.75, 4).unwrap();
    let diffuse_mat = StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::WHITE,
            metallic: 0.0,
            roughness: 0.95,
            ..Default::default()
        })
        .unwrap(),
    ));
    let chrome_mat = StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::WHITE,
            metallic: 1.0,
            roughness: 0.05,
            ..Default::default()
        })
        .unwrap(),
    ));

    // Left sphere (x = -1.75): Matte white diffuse lit by Camera HDR diffuse SH IBL.
    let left_tf = Transform::from_translation(Vec3::new(-1.75, -0.25, 0.0));
    world.spawn((
        Mesh3d::from_mesh(sphere_mesh.clone()),
        diffuse_mat,
        left_tf,
        GlobalTransform::from_affine(left_tf.affine()),
    ));

    // Center sphere (x = 0.0): Polished chrome reflecting Camera HDR specular IBL.
    let center_tf = Transform::from_translation(Vec3::new(0.0, -0.25, 0.0));
    world.spawn((
        Mesh3d::from_mesh(sphere_mesh.clone()),
        chrome_mat.clone(),
        center_tf,
        GlobalTransform::from_affine(center_tf.affine()),
    ));

    // Right sphere (x = +1.75): Polished chrome inside local ReflectionProbe3dSource (.exr HDR).
    let right_tf = Transform::from_translation(Vec3::new(1.75, -0.25, 0.0));
    world.spawn((
        Mesh3d::from_mesh(sphere_mesh),
        chrome_mat,
        right_tf,
        GlobalTransform::from_affine(right_tf.affine()),
    ));
    world.spawn((
        ReflectionProbe3dSource {
            image: probe_ref,
            half_extents: Vec3::splat(0.95),
            edge_blend: 0.0,
            priority: 10,
        },
        right_tf,
        GlobalTransform::from_affine(right_tf.affine()),
    ));

    let extent = Extent2d::new(WIDTH, HEIGHT).unwrap();
    let image_packet = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
        .unwrap()
        .with_hdr();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let eye = Vec3::new(0.0, 0.15, 5.2);
    let camera_world = look_to_mat4(eye, Vec3::NEG_Z, Vec3::Y).inverse();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image_packet.image()),
        viewport,
        order: 0,
        mapping: CameraProjection::Perspective {
            fov_y: 48.0_f32.to_radians(),
            near: 0.1,
            far: Some(50.0),
        }
        .view_mapping(camera_world, viewport)
        .unwrap()
        .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });

    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();

    // Warmup frames 1..=2 to complete initial IBL baking and settle frame-graph pools.
    let settle_submission = |renderer: &mut Renderer, submission: wgpu::SubmissionIndex| {
        gpu.device()
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(Duration::from_secs(10)),
            })
            .unwrap();
        renderer.poll_gpu().unwrap();
    };
    let mut last_output = None;
    for frame in 1..=2 {
        let packet = build_image_render_frame_packet(generation, frame, &views, image_packet)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(&world, packet);
        let (output, report) = renderer.render_to_image(&world, &input).unwrap();
        last_output = Some(output);
        settle_submission(&mut renderer, report.submission);
    }

    // 8 consecutive settled steady-state frames: verify ZERO GPU texture & buffer reallocations!
    for frame in 3..=10 {
        let packet = build_image_render_frame_packet(generation, frame, &views, image_packet)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(&world, packet);
        // Drop the prior output before leasing the next steady-state target so pooled leases recycle.
        drop(last_output.take());
        let (output, report) = renderer.render_to_image(&world, &input).unwrap();
        assert_eq!(
            report.work.created_texture_calls, 0,
            "frame {frame} created {} GPU textures in steady state",
            report.work.created_texture_calls
        );
        assert_eq!(
            report.work.created_buffer_calls, 0,
            "frame {frame} created {} GPU buffers in steady state",
            report.work.created_buffer_calls
        );
        last_output = Some(output);
        settle_submission(&mut renderer, report.submission);
    }

    // Bounded asynchronous burst: back-to-back submissions without waiting must remain healthy
    // and recycle cleanly once the final submission settles.
    let mut last_async_submission = None;
    for frame in 11..=14 {
        let packet = build_image_render_frame_packet(generation, frame, &views, image_packet)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(&world, packet);
        let (output, report) = renderer.render_to_image(&world, &input).unwrap();
        last_output = Some(output);
        last_async_submission = Some(report.submission);
    }
    if let Some(submission) = last_async_submission {
        settle_submission(&mut renderer, submission);
    }

    let output = last_output.expect("rendered output");
    assert_eq!(
        output.native_texture().unwrap().format(),
        wgpu::TextureFormat::Rgba16Float,
        "must read back pre-tonemap Rgba16Float HDR render target"
    );

    // Pre-tonemap Rgba16Float GPU readback via nara_render_core::gpu::FrameReadback.
    let mut readback = FrameReadback::default();
    let raw_hdr = readback
        .read_image(&gpu, &output, Duration::from_secs(10))
        .unwrap();
    assert_eq!(raw_hdr.len(), (WIDTH * HEIGHT * 8) as usize);
    let hdr_pixels = decode_rgba16f_readback(&raw_hdr);

    // 1. Skybox upper-right (sun side) vs upper-left (opposite dim sky):
    let (sky_left_mean, sky_left_max) = region_stats(&hdr_pixels, WIDTH, 16, 16, 140, 110);
    let (sky_right_mean, sky_right_max) = region_stats(&hdr_pixels, WIDTH, 360, 16, 496, 110);
    println!(
        "Skybox left (dim) mean={sky_left_mean:?} max={sky_left_max:?} | Skybox right (sun) mean={sky_right_mean:?} max={sky_right_max:?}"
    );
    assert!(
        sky_right_max[0] > 8.0,
        "expected linear HDR skybox sun peak R > 8.0 (> 1.0 unclamped!), got {sky_right_max:?}"
    );
    assert!(
        sky_left_mean[0] < 0.4 && sky_right_max[0] > sky_left_mean[0] * 20.0,
        "expected strong directional HDR skybox asymmetry: sun={sky_right_max:?}, dim={sky_left_mean:?}"
    );

    // 2. Left diffuse sphere: sun-facing right cheek vs shadow-facing left cheek.
    // Sphere at (-1.75, -0.25, 0) projects around x ≈ 140, y ≈ 160 (radius ≈ 45 px).
    let (diff_left_mean, _) = region_stats(&hdr_pixels, WIDTH, 108, 138, 128, 178);
    let (diff_right_mean, diff_right_max) = region_stats(&hdr_pixels, WIDTH, 152, 138, 174, 178);
    println!(
        "Diffuse sphere left-cheek={diff_left_mean:?} | right-cheek(sun-facing)={diff_right_mean:?} max={diff_right_max:?}"
    );
    assert!(
        diff_right_mean[0] > diff_left_mean[0] * 1.4,
        "expected diffuse SH IBL directional asymmetry: right={diff_right_mean:?} vs left={diff_left_mean:?}"
    );

    // 3. Center chrome sphere (Camera HDR specular IBL): projects around x ≈ 256, y ≈ 160.
    let (_chrome_mean, chrome_max) = region_stats(&hdr_pixels, WIDTH, 212, 116, 300, 204);
    println!("Center chrome sphere (Camera HDR specular IBL) max={chrome_max:?}");
    assert!(
        chrome_max[0] > 2.5,
        "expected linear HDR specular IBL reflection peak R > 2.5 (> 1.0!), got {chrome_max:?}"
    );

    // 4. Right chrome sphere (ReflectionProbe3dSource .exr HDR): projects around x ≈ 372, y ≈ 160.
    let (_probe_mean, probe_max) = region_stats(&hdr_pixels, WIDTH, 328, 116, 416, 204);
    println!("Right chrome sphere (ReflectionProbe3dSource EXR HDR) max={probe_max:?}");
    assert!(
        probe_max[2] > 4.0 && probe_max[2] > probe_max[0] * 2.0,
        "expected linear HDR ReflectionProbe3dSource cool-blue peak B > 4.0 (> 1.0!), got {probe_max:?}"
    );

    // Write tone-mapped visual inspection PNG when NARA_W107_HDR_PNG is set.
    if let Some(path) = std::env::var_os("NARA_W107_HDR_PNG") {
        let out_path = std::path::PathBuf::from(path);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let tonemapped = aces_tonemap_to_srgb_rgba8(&hdr_pixels);
        nara_render_host::write_rgba8_png(&out_path, WIDTH, HEIGHT, &tonemapped).unwrap();
        println!(
            "Wrote tone-mapped HDR inspection PNG to {}",
            out_path.display()
        );
    }

    renderer.check_errors().unwrap();
}
