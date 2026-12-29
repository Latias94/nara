use crate::{
    AmbientLight, CameraProjection, DetailLayer3d, DirectionalLight, Gpu3dPass, Material3dAsset,
    Material3dDescriptor, Mesh3d, StandardMaterial, SurfaceMapping3d, TextureRef, geometry,
    gpu::readback::read_image,
};
use nara_asset::{
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    model::MeshAsset,
};
use nara_core::{Mat4, Quat, Vec2, Vec3};
use nara_ecs::World;
use nara_render_core::{
    Color, Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{RenderInput, Renderer, post_process::HdrSettings},
};
use nara_render_host::{OffscreenRunner, write_rgba8_png};
use nara_scene::spatial::{GlobalTransform, Transform};
use std::{f32::consts::TAU, sync::Arc};

const WIDTH: usize = 1152;
const HEIGHT: usize = 768;

fn capture(name: &str, pixels: &[[u8; 4]]) {
    if let Some(dir) = std::env::var_os("NARA_DETAIL_CAPTURE") {
        std::fs::create_dir_all(&dir).unwrap();
        write_rgba8_png(
            std::path::Path::new(&dir).join(name),
            WIDTH as u32,
            HEIGHT as u32,
            pixels.as_flattened(),
        )
        .unwrap();
    }
}

// Bake small repeatable image fixtures with a full box-filtered mip chain.
fn texture(space: ImageColorSpace, sample: impl Fn(f32, f32) -> [u8; 3]) -> TextureRef {
    const SIDE: usize = 128;
    let mut pixels = Vec::new();
    for y in 0..SIDE {
        for x in 0..SIDE {
            let [r, g, b] = sample(
                (x as f32 + 0.5) / SIDE as f32,
                (y as f32 + 0.5) / SIDE as f32,
            );
            pixels.push([r, g, b, 255]);
        }
    }
    let mut width = SIDE;
    while width > 1 {
        let start = pixels.len() - width * width;
        for y in (0..width).step_by(2) {
            for x in (0..width).step_by(2) {
                let i = start + y * width + x;
                pixels.push(std::array::from_fn(|c| {
                    let total: u32 = [i, i + 1, i + width, i + width + 1]
                        .map(|p| u32::from(pixels[p][c]))
                        .iter()
                        .sum();
                    ((total + 2) / 4) as u8
                }));
            }
        }
        width /= 2;
    }
    TextureRef::inline(
        ImageAsset::with_mips(
            ImageExtent::new(SIDE as u32, SIDE as u32),
            ImageFormat::Rgba8,
            space,
            SIDE.ilog2() + 1,
            pixels.into_flattened(),
        )
        .unwrap(),
    )
}

fn normal_map(height: impl Fn(f32, f32) -> f32, slope: f32) -> TextureRef {
    texture(ImageColorSpace::Linear, |u, v| {
        let step = 1.0 / 128.0;
        let dx = height(u - step, v) - height(u + step, v);
        let dy = height(u, v - step) - height(u, v + step);
        let n = Vec3::new(dx * slope, dy * slope, 1.0).normalize();
        n.to_array().map(|x| (x * 127.5 + 127.5).round() as u8)
    })
}

fn layers() -> [DetailLayer3d; 3] {
    let brick = |u: f32, v: f32| {
        let row = (v * 4.0).floor();
        let x = (u * 2.0 + row * 0.5).rem_euclid(1.0);
        let y = (v * 4.0).rem_euclid(1.0);
        ((x.min(1.0 - x) * 2.0).min(y.min(1.0 - y)) * 12.0 - 0.45).clamp(0.0, 1.0)
    };
    let rock = |u: f32, v: f32| {
        let x = u * TAU;
        let y = v * TAU;
        let a = x + 0.27 * (3.0 * y + (x + y).sin()).sin() + 0.09 * (5.0 * x - 7.0 * y).cos();
        let b = y + 0.24 * (2.0 * x - y.cos()).cos() + 0.07 * (9.0 * y + 3.0 * x).sin();
        (2.0 * a + b).sin() * (3.0 * b - a).cos()
            + 0.33 * (7.0 * a + 5.0 * b).cos()
            + 0.16 * (13.0 * b - 9.0 * a).sin()
            + 0.085 * (23.0 * a + 17.0 * b).cos()
    };
    let weave = |u: f32, v: f32| {
        let x = TAU * u * 4.0;
        let y = TAU * v * 4.0;
        let warp = 0.5 + 0.5 * x.cos() * y.cos();
        warp * (2.0 * x).cos() + (1.0 - warp) * (2.0 * y).cos()
    };
    [
        DetailLayer3d {
            mapping: SurfaceMapping3d::Uv0,
            uv_scale: Vec2::new(9.0, 4.5),
            albedo: Some(texture(ImageColorSpace::Srgb, |u, v| {
                let h = brick(u, v);
                let grain = (9.0 * (TAU * (u * 31.0 + v * 19.0)).cos()) as i16;
                [
                    (142.0 + 82.0 * h) as u8,
                    (200.0 - 50.0 * h) as u8,
                    (232.0 - 117.0 * h) as u8,
                ]
                .map(|x| (i16::from(x) + grain) as u8)
            })),
            normal: Some(normal_map(brick, 0.9)),
            mask: Some(texture(ImageColorSpace::Linear, |_, v| {
                [((0.76 - v) * 1900.0) as u8; 3]
            })),
            ..Default::default()
        },
        DetailLayer3d {
            mapping: SurfaceMapping3d::WorldTriplanar { sharpness: 4.0 },
            uv_scale: Vec2::splat(1.4),
            normal: Some(normal_map(rock, 0.73)),
            roughness: Some(texture(ImageColorSpace::Linear, |u, v| {
                [(128.0 + rock(u, v) * 102.0) as u8; 3]
            })),
            ..Default::default()
        },
        DetailLayer3d {
            mapping: SurfaceMapping3d::Uv1,
            uv_scale: Vec2::new(8.0, 16.0),
            albedo: Some(texture(ImageColorSpace::Linear, |u, v| {
                [(128.0 + weave(u, v) * 103.0) as u8; 3]
            })),
            normal: Some(normal_map(weave, 0.65)),
            mask: Some(texture(ImageColorSpace::Linear, |u, _| {
                [if (u - 0.5).abs() < 0.052 { 0 } else { 255 }; 3]
            })),
            ..Default::default()
        },
    ]
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn detail_showcase_and_zero_mask_identity() {
    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let info = gpu.adapter().get_info();
    assert_eq!(
        info.backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    eprintln!("Vulkan adapter {}", info.name);
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    let mut world = World::new();
    let camera = world.spawn(HdrSettings::linear()).id();
    world.spawn(AmbientLight {
        intensity: 0.18,
        ..Default::default()
    });
    for (direction, intensity) in [
        (Vec3::new(-0.55, 0.7, 0.85), 2.9),
        (Vec3::new(1.0, 0.5, -0.6), 1.6),
    ] {
        world.spawn((
            DirectionalLight {
                intensity,
                ..Default::default()
            },
            GlobalTransform::from_transform(Transform::from_rotation(Quat::from_rotation_arc(
                Vec3::Z,
                direction.normalize(),
            ))),
        ));
    }
    let sphere = geometry::sphere(0.91, 128, 64).unwrap();
    let mut attributes = sphere.attributes().clone();
    attributes.tex_coords_1 = Some(
        attributes
            .tex_coords_0
            .as_ref()
            .unwrap()
            .iter()
            .map(|uv| Vec2::new(uv.y, uv.x))
            .collect(),
    );
    let mesh = Arc::new(
        MeshAsset::new(
            sphere.positions().to_vec(),
            sphere.indices().iter().collect(),
            attributes,
        )
        .unwrap(),
    );
    let mut subjects = Vec::new();
    for (x, base_color) in [
        (-2.1, Color::rgb(0.57, 0.25, 0.15)),
        (0.0, Color::rgb(0.3, 0.34, 0.39)),
        (2.1, Color::rgb(0.05, 0.29, 0.46)),
    ] {
        let asset = Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                base_color,
                roughness: 0.49,
                ..Default::default()
            })
            .unwrap(),
        );
        for y in [1.05, -1.05] {
            let entity = world
                .spawn((
                    Mesh3d::from_mesh(mesh.clone()),
                    StandardMaterial::from_asset(asset.clone()),
                    GlobalTransform::from_transform(Transform::from_translation(Vec3::new(
                        x, y, 0.0,
                    ))),
                ))
                .id();
            if y > 0.0 {
                subjects.push(entity);
            }
        }
    }
    let extent = Extent2d::new(WIDTH as u32, HEIGHT as u32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: CameraProjection::Orthographic {
            zoom: 1.0,
            height: 4.2,
            near: 0.1,
            far: 20.0,
        }
        .view_mapping(Mat4::from_translation(Vec3::Z * 6.0), viewport)
        .unwrap()
        .into(),
        load: ViewLoadOp::Clear(Color::rgb(0.016, 0.022, 0.034)),
    });
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut frame = 0;
    let mut render = |world: &World| {
        frame += 1;
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        let (output, report) = renderer.render_to_image(world, &input).unwrap();
        assert_eq!(report.world_instances(input.packet().target()), 6);
        let pixels = read_image(&gpu, &output);
        renderer.check_errors().unwrap();
        pixels
    };
    let reference = render(&world);
    capture("detail_reference.png", &reference);
    let zero = texture(ImageColorSpace::Linear, |_, _| [0; 3]);
    let layers = layers();
    for (&id, layer) in subjects.iter().zip(&layers) {
        world.entity_mut(id).insert(DetailLayer3d {
            mask: Some(zero.clone()),
            ..layer.clone()
        });
    }
    let masked = render(&world);
    capture("detail_zero_mask.png", &masked);
    let error = reference
        .as_flattened()
        .iter()
        .zip(masked.as_flattened())
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap();
    eprintln!("Zero-mask max channel delta {error}");
    assert!(error <= 1);
    for (&id, layer) in subjects.iter().zip(layers) {
        world.entity_mut(id).insert(layer);
    }
    let result = render(&world);
    capture("detail_showcase.png", &result);
    let split = WIDTH * HEIGHT / 2;
    assert!(
        result[split..] == reference[split..],
        "shared base materials changed"
    );
    for column in 0..3 {
        let changed = result[..split]
            .iter()
            .zip(&reference)
            .enumerate()
            .filter(|(i, (a, b))| {
                i % WIDTH / (WIDTH / 3) == column
                    && a.iter().zip(b.iter()).any(|(x, y)| x.abs_diff(*y) > 4)
            })
            .count();
        eprintln!("Column {column} changed {changed} pixels");
        assert!(changed > 4000);
    }
    // Isolate each contribution while leaving the other maps and atlas sharing active.
    world
        .get_mut::<DetailLayer3d>(subjects[0])
        .unwrap()
        .albedo_strength = 0.0;
    world
        .get_mut::<DetailLayer3d>(subjects[1])
        .unwrap()
        .roughness_strength = 0.0;
    world
        .get_mut::<DetailLayer3d>(subjects[2])
        .unwrap()
        .normal_strength = 0.0;
    let reduced = render(&world);
    for column in 0..3 {
        let changed = result[..split]
            .iter()
            .zip(&reduced)
            .enumerate()
            .filter(|(i, (a, b))| {
                i % WIDTH / (WIDTH / 3) == column
                    && a.iter().zip(b.iter()).any(|(x, y)| x.abs_diff(*y) > 2)
            })
            .count();
        assert!(
            changed > 500,
            "column {column} isolated response: {changed}"
        );
    }
}
