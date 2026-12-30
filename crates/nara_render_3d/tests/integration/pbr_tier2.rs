use std::{
    f32::consts::{FRAC_PI_2, PI},
    path::PathBuf,
    sync::Arc,
};

use nara_asset::{
    AssetProductRef, AssetServer, Assets,
    image::{
        AddressMode, ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor,
    },
    model::{
        AlphaMode, Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes,
        ShadingModel3d, TextureBinding3d, TextureUvSet, UvTransform2d,
    },
};
use nara_core::{Color, Mat4, Quat, Vec2, Vec3, Vec4};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    Camera, CameraProjection, CameraShading3d, DirectionalLight, EnvironmentMap, Fog3d, FogMode3d,
    Gpu3dPass, Mesh3d, MsaaSamples, ReflectionProbe3d, RenderLayers, StandardMaterial,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, GpuDeviceRequirements, RenderInput, Renderer},
    graph::PassId,
};
use nara_render_host::{OffscreenRunner, write_rgba8_png};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};

use crate::common::{ImageReadback, capture_pixels};

const SIDE: u32 = 65;
const SAMPLE_MODES: [MsaaSamples; 2] = [MsaaSamples::Off, MsaaSamples::X4];
const PROJECTION: CameraProjection = CameraProjection::Orthographic {
    zoom: 1.0,
    height: 2.0,
    near: 0.1,
    far: 12.0,
};

struct Fixture {
    world: World,
    gpu: GpuContext,
    renderer: Renderer,
    readback: ImageReadback,
    image: RenderImagePacket,
    views: ExtractedViews,
    generation: RenderFrameSourceGeneration,
    frame: u64,
    camera: Entity,
    x_offset: u32,
}

impl Fixture {
    fn new(split: bool, texture_limit: u32) -> Self {
        let gpu = OffscreenRunner::request_gpu(
            Some(if cfg!(target_os = "macos") {
                wgpu::Backends::METAL
            } else {
                wgpu::Backends::VULKAN
            }),
            Some(GpuDeviceRequirements {
                contract: nara_render_settings::GpuShaderContract::Restricted,
                required_limits: wgpu::Limits {
                    max_sampled_textures_per_shader_stage: texture_limit,
                    ..wgpu::Limits::default()
                },
                ..Default::default()
            }),
        )
        .unwrap();
        assert_eq!(
            gpu.adapter().get_info().backend,
            if cfg!(target_os = "macos") {
                wgpu::Backend::Metal
            } else {
                wgpu::Backend::Vulkan
            }
        );
        assert_eq!(
            gpu.device().limits().max_sampled_textures_per_shader_stage,
            texture_limit
        );
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(
                nara_render_core::ViewPipelineId::RENDER_3D,
                Gpu3dPass::default(),
            )
            .unwrap();
        let x_offset = if split { SIDE } else { 0 };
        let extent = Extent2d::new(SIDE + x_offset, SIDE).unwrap();
        let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
            .unwrap()
            .with_post_process_mode(PostProcessMode::Disabled);
        let mut world = World::new();
        let camera = world.spawn(Camera::pbr_3d()).id();
        let mut views = ExtractedViews::default();
        let mut push_view = |camera_entity, x, load| {
            let viewport = ViewportRect::new(x, 0, SIDE, SIDE).unwrap();
            views.push(ExtractedView {
                view_layers: if split && x == 0 {
                    RenderLayers::layer(2)
                } else {
                    RenderLayers::DEFAULT
                }
                .mask(),
                id: RenderViewId::try_acquire().unwrap(),
                camera_entity,
                target: RenderTarget::Image(image.image()),
                order: x as i32,
                viewport,
                mapping: PROJECTION
                    .view_mapping(Mat4::IDENTITY, viewport)
                    .unwrap()
                    .into(),
                load,
            });
        };
        let mut clear = ViewLoadOp::Clear(Color::BLACK);
        if split {
            let adjacent = world
                .spawn(Camera::pbr_3d().with_render_layers(RenderLayers::layer(2)))
                .id();
            push_view(adjacent, 0, ViewLoadOp::Clear(Color::rgb(1.0, 0.0, 0.0)));
            clear = ViewLoadOp::ClearViewport(Color::BLACK);
        }
        push_view(camera, x_offset, clear);
        Self {
            readback: ImageReadback::new(&gpu, extent),
            gpu,
            renderer,
            world,
            image,
            views,
            camera,
            x_offset,
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            frame: 0,
        }
    }

    fn render(&mut self, samples: MsaaSamples, capture: &str, uses_mips: bool) -> Vec<[u8; 4]> {
        self.world
            .get_mut::<Camera>(self.camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        let packet =
            build_image_render_frame_packet(self.generation, self.frame, &self.views, self.image)
                .unwrap()
                .unwrap();
        self.frame += 1;
        let target = packet.target();
        let input = RenderInput::capture(&self.world, packet);
        let (output, report) = self.renderer.render_to_image(&self.world, &input).unwrap();
        assert_eq!(
            report
                .pass_ids(target)
                .contains(&PassId("3d.scene_color_mips")),
            uses_mips
        );
        let pixels = self.readback.read(&self.gpu, &output);
        self.renderer.check_errors().unwrap();
        capture_pixels(capture, samples, self.image.extent(), &pixels);
        pixels
    }

    fn pixel(&self, pixels: &[[u8; 4]], x: u32, y: u32) -> [u8; 4] {
        pixels[(y * self.image.extent().width + self.x_offset + x) as usize]
    }

    fn mesh(
        &mut self,
        half: Vec2,
        center: Vec3,
        angle: f32,
        descriptor: Material3dDescriptor,
    ) -> Entity {
        let positions = [
            -half,
            Vec2::new(half.x, -half.y),
            half,
            Vec2::new(-half.x, half.y),
        ];
        let uv = vec![Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO];
        let mesh = MeshAsset::new(
            positions.map(|p| p.extend(0.0)).to_vec(),
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                normals: Some(vec![Vec3::Z; 4]),
                tex_coords_1: Some(uv.iter().map(|uv| Vec2::new(1.0 - uv.x, uv.y)).collect()),
                tex_coords_0: Some(uv),
                colors: Some(vec![Vec4::new(1.0, 0.0, 0.0, 0.25); 4]),
                ..Default::default()
            },
        )
        .unwrap();
        self.world
            .spawn((
                Mesh3d::from_mesh(Arc::new(mesh)),
                pose(center, angle),
                InheritedVisibility::VISIBLE,
                material(descriptor),
            ))
            .id()
    }

    fn map(&mut self, id: u8, texels: &[[u8; 4]]) -> TextureBinding3d {
        let image = AssetProductRef::from_bytes([id; 32]).unwrap();
        let handle = self
            .world
            .get_resource_or_init::<AssetServer>()
            .reserve_product::<ImageAsset>(image)
            .unwrap();
        let asset = ImageAsset::new(
            ImageExtent::new(texels.len() as u32, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            bytemuck::cast_slice(texels).to_vec(),
        )
        .unwrap();
        self.world
            .get_resource_or_init::<Assets<ImageAsset>>()
            .insert(handle, asset);
        TextureBinding3d {
            texture: image.into(),
            sampler: SamplerDescriptor::NEAREST_CLAMP,
            uv_set: TextureUvSet::Uv0,
            uv_transform: UvTransform2d::IDENTITY,
        }
    }

    fn update(&mut self, entity: Entity, descriptor: Material3dDescriptor) {
        self.world.entity_mut(entity).insert(material(descriptor));
    }
}

fn pose(center: Vec3, angle: f32) -> GlobalTransform {
    GlobalTransform::from_transform(Transform {
        rotation: Quat::from_rotation_y(angle),
        ..Transform::from_translation(center)
    })
}

fn material(descriptor: Material3dDescriptor) -> StandardMaterial {
    StandardMaterial::from_asset(Arc::new(Material3dAsset::new(descriptor).unwrap()))
}

fn unlit(base_color: Color) -> Material3dDescriptor {
    Material3dDescriptor {
        base_color,
        shading_model: ShadingModel3d::Unlit,
        ..Default::default()
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn neutral_transmission_preserves_fog_exposure_and_sorted_blend_layers() {
    let mut fixture = Fixture::new(false, 14);
    let mut backgrounds = Vec::new();
    for (x, color) in [(-0.5, Vec3::Y), (0.5, Vec3::Z)] {
        let backdrop = fixture.mesh(
            Vec2::new(0.5, 1.0),
            Vec3::new(x, 0.0, -8.0),
            0.0,
            Material3dDescriptor {
                base_color: Color::BLACK,
                emissive: color.into(),
                ..Default::default()
            },
        );
        backgrounds.push((backdrop, color));
    }
    let blend = |color: Color| Material3dDescriptor {
        alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
        ..unlit(color)
    };
    fixture.mesh(
        Vec2::new(0.85, 0.45),
        Vec3::NEG_Z * 5.0,
        0.0,
        blend(Color::rgba(1.0, 0.0, 0.0, 0.65)),
    );
    fixture.mesh(
        Vec2::new(0.65, 0.2),
        Vec3::new(0.0, 0.28, -2.0),
        0.0,
        blend(Color::rgba(0.0, 1.0, 0.0, 0.65)),
    );
    let glass = fixture.mesh(
        Vec2::splat(0.94),
        Vec3::NEG_Z * 4.0,
        0.0,
        Material3dDescriptor::default(),
    );
    let neutral = Material3dDescriptor {
        transmission_factor: 1.0,
        ior: 1.0,
        roughness: 1.0,
        ..Default::default()
    };
    let assert_matching = |fixture: &Fixture, baseline: &[[u8; 4]], transmitted: &[[u8; 4]]| {
        for (x, y) in [(13, 13), (50, 13), (13, 43), (50, 43), (13, 27), (50, 27)] {
            let a = fixture.pixel(baseline, x, y);
            let b = fixture.pixel(transmitted, x, y);
            assert!(
                a.iter().zip(b).all(|(&a, b)| a.abs_diff(b) <= 2),
                "({x}, {y}): {a:?} -> {b:?}"
            );
        }
    };
    fixture.world.entity_mut(fixture.camera).insert(Fog3d {
        mode: FogMode3d::Linear {
            start: 0.0,
            end: 12.0,
        },
        color: Color::rgb(0.08, 0.03, 0.01),
        ..Default::default()
    });
    for samples in SAMPLE_MODES {
        fixture.world.entity_mut(glass).remove::<Mesh3d>();
        let baseline = fixture.render(samples, "transmission-fog-without-glass", false);
        let mesh = nara_render_3d::geometry::quad(Vec2::splat(1.88)).unwrap();
        fixture
            .world
            .entity_mut(glass)
            .insert(Mesh3d::from_mesh(mesh));
        fixture.update(glass, neutral.clone());
        let transmitted = fixture.render(samples, "transmission-fog-with-glass", true);
        assert_matching(&fixture, &baseline, &transmitted);
    }
    fixture.world.entity_mut(fixture.camera).remove::<Fog3d>();
    fixture
        .world
        .get_mut::<Camera>(fixture.camera)
        .unwrap()
        .pbr_mut()
        .unwrap()
        .exposure = -24.0;
    for (backdrop, color) in backgrounds {
        fixture.update(
            backdrop,
            Material3dDescriptor {
                base_color: Color::BLACK,
                emissive: (color * 16_777_216.0).into(),
                ..Default::default()
            },
        );
    }
    let mesh = fixture.world.entity_mut(glass).take::<Mesh3d>().unwrap();
    let baseline = fixture.render(
        MsaaSamples::Off,
        "transmission-low-exposure-without-glass",
        false,
    );
    assert!(fixture.pixel(&baseline, 50, 13)[2] > 240);
    fixture.world.entity_mut(glass).insert(mesh);
    let transmitted = fixture.render(
        MsaaSamples::Off,
        "transmission-low-exposure-with-glass",
        true,
    );
    assert_matching(&fixture, &baseline, &transmitted);
    fixture.update(
        glass,
        Material3dDescriptor {
            ior: 0.0,
            ..neutral
        },
    );
    let reflected = fixture.render(MsaaSamples::Off, "transmission-zero-ior", true);
    assert!(fixture.pixel(&reflected, 50, 13)[2] < 5);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn anisotropic_reflection_rotates_in_the_environment_and_local_probe() {
    let mut fixture = Fixture::new(false, 14);
    let environment = EnvironmentMap::try_cubemap(
        16,
        [Vec3::X, Vec3::X, Vec3::Z, Vec3::Z, Vec3::ZERO, Vec3::ZERO]
            .map(|color| vec![(color * 2.0).to_array(); 16 * 16]),
    )
    .unwrap();
    let panel = fixture.mesh(
        Vec2::ONE,
        Vec3::NEG_Z * 4.0,
        0.0,
        Material3dDescriptor::default(),
    );
    for source in ["sky", "probe"] {
        if source == "sky" {
            fixture
                .world
                .entity_mut(fixture.camera)
                .insert(environment.clone());
        } else {
            fixture
                .world
                .entity_mut(fixture.camera)
                .remove::<EnvironmentMap>();
            fixture.world.spawn((
                ReflectionProbe3d::new(environment.clone(), Vec3::splat(3.0)),
                pose(Vec3::NEG_Z * 4.0, 0.0),
            ));
        }
        let [horizontal, vertical] = [("horizontal", 0.0), ("vertical", FRAC_PI_2)].map(
            |(direction, anisotropy_rotation)| {
                fixture.update(
                    panel,
                    Material3dDescriptor {
                        base_color: Color::WHITE,
                        metallic: 1.0,
                        roughness: 0.18,
                        anisotropy_strength: 1.0,
                        anisotropy_rotation,
                        ..Default::default()
                    },
                );
                let pixels = fixture.render(
                    MsaaSamples::Off,
                    &format!("anisotropic-{source}-{direction}"),
                    false,
                );
                fixture.pixel(&pixels, SIDE / 2, SIDE / 2)
            },
        );
        assert!(
            horizontal[0] > horizontal[2].saturating_add(80)
                && vertical[2] > vertical[0].saturating_add(80),
            "{source}: {horizontal:?} -> {vertical:?}"
        );
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn transmission_absorption_uses_the_geometric_interface_under_nonuniform_scale() {
    let mut fixture = Fixture::new(false, 14);
    fixture.mesh(Vec2::ONE, Vec3::NEG_Z * 6.0, 0.0, unlit(Color::WHITE));
    let glass = Material3dDescriptor {
        transmission_factor: 1.0,
        ior: 1.0,
        thickness_factor: 1.0,
        attenuation_distance: 1.0,
        attenuation_color: nara_core::LinearRgb::new(0.5, 0.7, 0.9),
        ..Default::default()
    };
    let entity = fixture.mesh(Vec2::new(0.09, 0.9), Vec3::NEG_Z * 3.0, 0.0, glass.clone());
    fixture
        .world
        .entity_mut(entity)
        .insert(GlobalTransform::from_transform(Transform {
            translation: Vec3::NEG_Z * 3.0,
            scale: Vec3::new(10.0, 1.0, 1.0),
            ..Default::default()
        }));
    let planar = fixture.render(MsaaSamples::Off, "transmission-flat-normal", true);
    let normal = fixture.map(42, &[[218, 128, 218, 255]]);
    fixture.update(
        entity,
        Material3dDescriptor {
            normal_texture: Some(normal),
            ..glass
        },
    );
    let tilted = fixture.render(MsaaSamples::Off, "transmission-tilted-normal", true);
    let [flat, mapped] = [&planar, &tilted].map(|pixels| fixture.pixel(pixels, 32, 32));
    assert!((175..=198).contains(&flat[0]), "{flat:?}");
    assert!(
        flat.iter().zip(mapped).all(|(&a, b)| a.abs_diff(b) <= 2),
        "{flat:?} -> {mapped:?}"
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn detail_roughness_generates_the_transmission_mips_it_samples() {
    use nara_render_3d::DetailLayer3d;

    let mut fixture = Fixture::new(false, 16);
    fixture.mesh(Vec2::ONE, Vec3::NEG_Z * 6.0, 0.0, unlit(Color::WHITE));
    let glass = Material3dDescriptor {
        transmission_factor: 1.0,
        ior: 1.5,
        roughness: 0.0,
        ..Default::default()
    };
    let pane = fixture.mesh(Vec2::ONE, Vec3::NEG_Z * 3.0, 0.0, glass.clone());
    let roughness = fixture.map(34, &[[255; 4]]).texture;
    // At the center, both procedural sine waves peak, adding 2/3 * 0.75.
    // Together with the map they saturate roughness and sample the last mip.
    fixture.world.entity_mut(pane).insert(DetailLayer3d {
        detail_uv_scale: 0.5,
        detail_roughness_strength: 0.75,
        roughness: Some(roughness),
        ..Default::default()
    });
    let detailed = fixture.render(MsaaSamples::Off, "detail-transmission", true);
    fixture.world.entity_mut(pane).remove::<DetailLayer3d>();
    fixture.update(
        pane,
        Material3dDescriptor {
            roughness: 1.0,
            ..glass
        },
    );
    let reference = fixture.render(MsaaSamples::Off, "detail-transmission-reference", true);
    let center = fixture.pixel(&reference, 32, 32);
    assert!(center[0] > 200, "{center:?}");
    assert_eq!(fixture.pixel(&detailed, 32, 32), center);
}

#[cfg(feature = "shader-reflect")]
#[test]
#[ignore = "requires a native Vulkan adapter"]
fn detail_preserves_degenerate_uv1_normals_and_continuous_positive_weights() {
    use nara_render_3d::{DetailLayer3d, ShaderMaterial3d, SurfaceMapping3d};

    let mut fixture = Fixture::new(false, 16);
    // The UV derivatives span XY but the vertex normal lies in that same plane.
    // The UV1 tangent is valid along X while the handedness is zero.
    let mesh = MeshAsset::new(
        vec![
            Vec3::new(-1.0, -1.0, 0.0),
            Vec3::new(3.0, -1.0, 0.0),
            Vec3::new(-1.0, 3.0, 0.0),
        ],
        vec![0, 1, 2],
        MeshAttributes {
            normals: Some(vec![Vec3::Y; 3]),
            tex_coords_1: Some(vec![Vec2::ZERO, Vec2::X, Vec2::Y]),
            ..Default::default()
        },
    )
    .unwrap();
    let shader = ShaderMaterial3d::from_wgsl(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f {
            return vec3f((input.base_color.r - 0.5) * 8000.0, input.world_normal.y, abs(input.world_normal.x));
        }",
    ).unwrap();
    let actor = fixture
        .world
        .spawn((
            Mesh3d::from_mesh(Arc::new(mesh)),
            pose(Vec3::NEG_Z * 3.0, 0.0),
            InheritedVisibility::VISIBLE,
            material(Material3dDescriptor {
                base_color: Color::rgb(0.5, 0.5, 0.5),
                ..Default::default()
            }),
            shader,
        ))
        .id();
    let mut layer = DetailLayer3d {
        albedo: Some(fixture.map(41, &[[255; 4]]).texture),
        normal: Some(fixture.map(42, &[[230, 128, 255, 255]]).texture),
        mapping: SurfaceMapping3d::Uv1,
        ..Default::default()
    };
    let mut previous = None;
    for strength in [0.0, 0.00005, 0.0001, 0.0002, 1.0] {
        layer.strength = strength;
        fixture.world.entity_mut(actor).insert(layer.clone());
        let frame = fixture.render(MsaaSamples::Off, "detail-weight", false);
        let [red, green, blue, _] = fixture.pixel(&frame, 32, 32);
        assert!(green > 250 && blue < 2, "{strength}: {green} {blue}");
        if let Some(last) = previous {
            assert!(red > last, "{strength}: {last} -> {red}");
        } else {
            assert_eq!(red, 0);
        }
        previous = Some(red);
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn stock_transmission_refracts_absorbs_and_blurs_a_view_local_snapshot() {
    let mut fixture = Fixture::new(true, 14);
    for (x, color) in [
        (-0.5, Color::rgb(0.0, 1.0, 0.0)),
        (0.5, Color::rgb(0.0, 0.0, 1.0)),
    ] {
        fixture.mesh(
            Vec2::new(0.5, 1.05),
            Vec3::new(x, 0.0, -6.0),
            0.0,
            unlit(color),
        );
    }
    let mut transmission_map = fixture.map(1, &[[255, 0, 0, 255], [0, 255, 255, 255]]);
    transmission_map.uv_set = TextureUvSet::Uv1;
    transmission_map.uv_transform.offset.x = 1.0;
    transmission_map.sampler.address_mode_u = AddressMode::Repeat;
    let thickness_map = fixture.map(2, &[[0, 128, 0, 255]]);
    let reference = Material3dDescriptor {
        transmission_factor: 1.0,
        transmission_texture: Some(transmission_map),
        thickness_factor: 1.2,
        thickness_texture: Some(thickness_map),
        ior: 1.0,
        roughness: 0.0,
        ..Default::default()
    };
    let glass = fixture.mesh(
        Vec2::splat(0.92),
        Vec3::NEG_Z * 3.0,
        0.67,
        reference.clone(),
    );
    for samples in SAMPLE_MODES {
        fixture.update(glass, reference.clone());
        let straight = fixture.render(samples, "pbr-tier2-straight", true);
        fixture.update(
            glass,
            Material3dDescriptor {
                ior: 1.5,
                ..reference.clone()
            },
        );
        let refracted = fixture.render(samples, "pbr-tier2-refracted", true);
        fixture.update(
            glass,
            Material3dDescriptor {
                ior: 1.5,
                attenuation_color: nara_core::LinearRgb::new(1.0, 0.25, 1.0),
                attenuation_distance: 0.65,
                ..reference.clone()
            },
        );
        let absorbed = fixture.render(samples, "pbr-tier2-absorbed", true);
        fixture.update(
            glass,
            Material3dDescriptor {
                ior: 1.5,
                roughness: 1.0,
                base_color: Color::rgba(1.0, 1.0, 1.0, 0.75),
                alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
                ..reference.clone()
            },
        );
        let blurred = fixture.render(samples, "pbr-tier2-rough-transmission", true);
        let pixel = |pixels: &[[u8; 4]]| fixture.pixel(pixels, 34, 32);
        assert!(
            pixel(&straight)[2] > 235,
            "{samples:?} {:?}",
            pixel(&straight)
        );
        assert!(
            pixel(&refracted)[1] > 220 && pixel(&refracted)[2] < 30,
            "{samples:?} {:?}",
            pixel(&refracted)
        );
        assert!(
            (95..180).contains(&pixel(&absorbed)[1]),
            "{samples:?} {:?}",
            pixel(&absorbed)
        );
        let [r, g, b, a] = pixel(&blurred);
        assert!(
            r < 4 && g > 135 && b > 175 && a == 255,
            "{samples:?} {r} {g} {b} {a}"
        );
        assert_eq!(
            blurred[(32 * fixture.image.extent().width + SIDE - 1) as usize],
            [255, 0, 0, 255]
        );
        if samples == MsaaSamples::X4
            && let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR")
        {
            let path = PathBuf::from(directory).join("pbr-tier2-rough-transmission-vulkan.png");
            let extent = fixture.image.extent();
            write_rgba8_png(
                path,
                extent.width,
                extent.height,
                bytemuck::cast_slice(&blurred),
            )
            .unwrap();
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn parallax_moves_mask_coverage_and_vertex_color_is_opt_in_at_fourteen_textures() {
    let mut fixture = Fixture::new(false, 14);
    fixture.world.entity_mut(fixture.camera).insert(Camera {
        pipeline: nara_render_data::CameraPipeline::Pbr3d(nara_render_data::Pbr3dCameraConfig {
            shading: CameraShading3d::Unlit,
            ..Default::default()
        }),

        ..Camera::pbr_3d()
    });
    fixture.mesh(
        Vec2::ONE,
        Vec3::NEG_Z * 6.0,
        0.0,
        unlit(Color::rgb(0.0, 1.0, 0.0)),
    );
    let base = fixture.map(3, &[[0, 0, 255, 0], [0, 0, 255, 255]]);
    let height = fixture.map(4, &[[64, 255, 255, 255]]);
    let reference = Material3dDescriptor {
        base_color_texture: Some(base),
        alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
        height_texture: Some(height),
        ..Default::default()
    };
    let plane = fixture.mesh(Vec2::splat(0.9), Vec3::NEG_Z * 3.0, 0.6, reference.clone());
    for samples in SAMPLE_MODES {
        fixture.update(plane, reference.clone());
        let flat = fixture.render(samples, "pbr-tier2-flat-mask", false);
        let pom = Material3dDescriptor {
            height_scale: 0.25,
            ..reference.clone()
        };
        fixture.update(plane, pom.clone());
        let displaced = fixture.render(samples, "pbr-tier2-parallax-mask", false);
        fixture.update(
            plane,
            Material3dDescriptor {
                shading_model: nara_asset::model::ShadingModel3d::Unlit,
                ..pom.clone()
            },
        );
        let unlit = fixture.render(samples, "unlit-parallax-mask", false);
        assert_eq!(
            unlit, displaced,
            "Unlit must displace the same mask in depth and color"
        );
        fixture.update(
            plane,
            Material3dDescriptor {
                use_vertex_colors: true,
                ..pom
            },
        );
        let tinted = fixture.render(samples, "pbr-tier2-vertex-mask", false);
        let pixel = |pixels: &[[u8; 4]]| fixture.pixel(pixels, 29, 32);
        assert_eq!(pixel(&flat), [0, 255, 0, 255]);
        assert_eq!(pixel(&displaced), [0, 0, 255, 255]);
        assert_eq!(pixel(&tinted), [0, 255, 0, 255]);
    }
    fixture
        .world
        .get_mut::<Camera>(fixture.camera)
        .unwrap()
        .pbr_mut()
        .unwrap()
        .shading = CameraShading3d::Lit;
    fixture.update(
        plane,
        Material3dDescriptor {
            transmission_factor: 1.0,
            emissive: nara_core::LinearRgb::new(1.0, 0.0, 0.0),
            ..reference
        },
    );
    let transmission = fixture.render(
        MsaaSamples::Off,
        "pbr-tier2-fourteen-texture-transmission",
        true,
    );
    assert_eq!(fixture.pixel(&transmission, 47, 32), [255, 0, 0, 255]);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn subsurface_red_mask_and_anisotropy_rgb_drive_distinct_lobes() {
    let mut fixture = Fixture::new(false, 16);
    let light = fixture
        .world
        .spawn((
            DirectionalLight {
                color: Color::WHITE,
                intensity: 1.0,
                shadows_enabled: false,
            },
            pose(Vec3::ZERO, PI),
        ))
        .id();
    let scattering = fixture.map(5, &[[255, 0, 0, 255], [0, 255, 255, 255]]);
    let plane = fixture.mesh(
        Vec2::splat(0.95),
        Vec3::NEG_Z * 3.0,
        0.0,
        Material3dDescriptor {
            subsurface_factor: 1.0,
            subsurface_texture: Some(scattering),
            subsurface_radius: 1.0,
            subsurface_color: nara_core::LinearRgb::new(1.0, 0.0, 0.0),
            ..Default::default()
        },
    );
    let backlit = fixture.render(MsaaSamples::Off, "pbr-tier2-subsurface", false);
    let [red, green, blue, _] = fixture.pixel(&backlit, 19, 32);
    assert!(red > 65 && green < 4 && blue < 4, "{red} {green} {blue}");
    assert_eq!(fixture.pixel(&backlit, 46, 32), [0, 0, 0, 255]);

    fixture
        .world
        .entity_mut(light)
        .insert(pose(Vec3::ZERO, 0.45));
    let brushing = fixture.map(
        6,
        &[
            [255, 128, 255, 255],
            [128, 255, 255, 255],
            [255, 128, 0, 255],
        ],
    );
    let polished = Material3dDescriptor {
        base_color: Color::rgb(0.5, 0.5, 0.5),
        metallic: 1.0,
        roughness: 0.37,
        anisotropy_strength: 0.8,
        anisotropy_texture: Some(brushing),
        ..Default::default()
    };
    fixture.update(plane, polished.clone());
    let brushed = fixture.render(MsaaSamples::Off, "pbr-tier2-anisotropy", false);
    fixture.update(
        plane,
        Material3dDescriptor {
            anisotropy_rotation: FRAC_PI_2,
            ..polished
        },
    );
    let turned = fixture.render(MsaaSamples::Off, "pbr-tier2-anisotropy-rotated", false);
    let brightness = |pixels: &[[u8; 4]], x| fixture.pixel(pixels, x, 32)[0];
    assert!(brightness(&brushed, 13) > brightness(&brushed, 32) + 25);
    assert!(brightness(&turned, 32) > brightness(&turned, 13) + 25);
    assert_eq!(brightness(&brushed, 52), brightness(&turned, 52));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pbr_tier2_streamable_scalar_packer_pinned_and_base_only_pixel_art() {
    use nara_asset::image::{
        ImageContentHash, ImageFlags, ImageMipLoadError, ImageMipProvider, MipmapFilterMode,
        StreamableImageDescriptor,
    };
    use nara_render_core::gpu::{MipStreamingConfig, RenderMemoryBudget};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ColorProvider {
        levels: Vec<Vec<u8>>,
        mip0_decodes: Arc<AtomicUsize>,
    }
    impl ImageMipProvider for ColorProvider {
        fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            if level == 0 {
                self.mip0_decodes.fetch_add(1, Ordering::Relaxed);
            }
            self.levels
                .get(level as usize)
                .cloned()
                .ok_or(ImageMipLoadError::OutOfRange {
                    level,
                    count: self.levels.len() as u32,
                })
        }
    }

    let make_streamable = |tag: &[u8],
                           color_space: ImageColorSpace,
                           mip0: [u8; 4],
                           tail: [u8; 4]|
     -> (ImageAsset, Arc<AtomicUsize>) {
        let extent = ImageExtent::new(256, 256);
        let mip_count = extent.mip_level_count(); // 9 mips
        let tail_base = 2; // 64x64 tail
        let mut levels = Vec::with_capacity(mip_count as usize);
        for level in 0..mip_count {
            let ext = extent.mip_extent(level).unwrap();
            let c = if level == 0 { mip0 } else { tail };
            levels.push(c.repeat(ext.pixel_count() as usize));
        }
        let mut tail_pixels = Vec::new();
        for bytes in &levels[tail_base as usize..] {
            tail_pixels.extend_from_slice(bytes);
        }
        let mip0_decodes = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(ColorProvider {
            levels,
            mip0_decodes: Arc::clone(&mip0_decodes),
        });
        let stable_id = ImageContentHash::for_streamable(
            extent,
            ImageFormat::Rgba8,
            color_space,
            ImageFlags::empty(),
            mip_count,
            *blake3::hash(tag).as_bytes(),
            tag,
        );
        let desc = StreamableImageDescriptor::new(
            extent,
            ImageFormat::Rgba8,
            color_space,
            ImageFlags::empty(),
            mip_count,
            tail_base,
            stable_id,
            tail_pixels,
            provider,
        )
        .unwrap();
        (ImageAsset::from_streamable(desc), mip0_decodes)
    };

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .expect("native WGPU adapter");
    let info = gpu.adapter().get_info();
    eprintln!(
        "3D PBR streamable proof on {} ({:?})",
        info.name, info.backend
    );
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();

    let extent = Extent2d::new(600, 300).unwrap();
    let readback = ImageReadback::new(&gpu, extent);
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget {
        mip_streaming: MipStreamingConfig::minimal_test(),
        ..RenderMemoryBudget::desktop()
    });
    let camera = world.spawn(Camera::pbr_3d()).id();
    // Use diffuse ambient lighting without a head-on directional light so clearcoat specular
    // highlight at N == H does not clip the base albedo readback to white.
    world.spawn(nara_render_3d::AmbientLight {
        color: Color::WHITE,
        intensity: 0.9,
    });

    let register = |world: &mut World, id: u8, asset: ImageAsset| -> AssetProductRef {
        let product = AssetProductRef::from_bytes([id; 32]).unwrap();
        let handle = world
            .get_resource_or_init::<AssetServer>()
            .reserve_product::<ImageAsset>(product)
            .unwrap();
        world
            .get_resource_or_init::<Assets<ImageAsset>>()
            .insert(handle, asset);
        product
    };

    // 1. FullPbr scalar map (clearcoat_texture) has white mip 0 and black tail -> MUST be pinned
    // at full resolution by ScalarPacker so the black tail is never baked into ScalarAtlas!
    let (scalar_img, scalar_mip0_decodes) = make_streamable(
        b"pbr-scalar-clearcoat",
        ImageColorSpace::Linear,
        [255, 255, 255, 255],
        [0, 0, 0, 255],
    );
    let scalar_hash = scalar_img.content_hash();
    let scalar_ref = register(&mut world, 91, scalar_img);

    // 2. BaseOnly pixel art albedo (Red mip 0, Yellow tail) -> MUST stay pinned at mip 0!
    let (pixel_art_img, pixel_art_mip0_decodes) = make_streamable(
        b"pbr-pixel-art-base-only",
        ImageColorSpace::Linear,
        [255, 0, 0, 255],
        [255, 255, 0, 255],
    );
    let pixel_art_hash = pixel_art_img.content_hash();
    let pixel_art_ref = register(&mut world, 92, pixel_art_img);

    // 3. Regular mipmapped streamable albedo (Green mip 0, Blue tail) -> tail first, then promotes!
    let (albedo_img, _) = make_streamable(
        b"pbr-streamable-albedo",
        ImageColorSpace::Linear,
        [0, 255, 0, 255],
        [0, 0, 255, 255],
    );
    let albedo_hash = albedo_img.content_hash();
    let albedo_ref = register(&mut world, 93, albedo_img);

    let spawn_quad = |world: &mut World, half: Vec2, center: Vec3, desc: Material3dDescriptor| {
        let positions = [
            -half,
            Vec2::new(half.x, -half.y),
            half,
            Vec2::new(-half.x, half.y),
        ];
        let uv = vec![Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO];
        let mesh = MeshAsset::new(
            positions.map(|p| p.extend(0.0)).to_vec(),
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                normals: Some(vec![Vec3::Z; 4]),
                tex_coords_0: Some(uv),
                ..Default::default()
            },
        )
        .unwrap();
        world.spawn((
            Mesh3d::from_mesh(Arc::new(mesh)),
            pose(center, 0.0),
            InheritedVisibility::VISIBLE,
            material(desc),
        ));
    };

    // Left quad: FullPbr (Lit + clearcoat_texture) using streamable scalar map + linear-mipmapped
    // streamable albedo. At 600x300 ortho width=4 height=2, half=(0.95, 0.95) spans 285x285 px so
    // a 256x256 texture has hardware LOD <= 0 and screen-coverage demand = mip 0.
    spawn_quad(
        &mut world,
        Vec2::new(0.95, 0.95),
        Vec3::new(-1.0, 0.0, -3.0),
        Material3dDescriptor {
            base_color: Color::WHITE,
            base_color_texture: Some(TextureBinding3d {
                texture: albedo_ref.into(),
                sampler: SamplerDescriptor::LINEAR_CLAMP,
                uv_set: TextureUvSet::Uv0,
                uv_transform: UvTransform2d::IDENTITY,
            }),
            metallic: 0.0,
            roughness: 1.0,
            clearcoat_factor: 1.0,
            clearcoat_texture: Some(TextureBinding3d {
                texture: scalar_ref.into(),
                sampler: SamplerDescriptor::LINEAR_CLAMP,
                uv_set: TextureUvSet::Uv0,
                uv_transform: UvTransform2d::IDENTITY,
            }),
            ..Default::default()
        },
    );

    // Right quad: BaseOnly pixel-art texture (stays pinned at mip 0!).
    let base_only_sampler = SamplerDescriptor {
        mipmap_filter: MipmapFilterMode::BaseOnly,
        ..SamplerDescriptor::NEAREST_CLAMP
    };
    spawn_quad(
        &mut world,
        Vec2::new(0.95, 0.95),
        Vec3::new(1.0, 0.0, -3.0),
        Material3dDescriptor {
            base_color: Color::WHITE,
            base_color_texture: Some(TextureBinding3d {
                texture: pixel_art_ref.into(),
                sampler: base_only_sampler,
                uv_set: TextureUvSet::Uv0,
                uv_transform: UvTransform2d::IDENTITY,
            }),
            shading_model: ShadingModel3d::Unlit,
            ..Default::default()
        },
    );

    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: RenderLayers::DEFAULT.mask(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: PROJECTION
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();

    let render_frame = |renderer: &mut Renderer, frame: u64| {
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(&world, packet);
        let (output, report) = renderer.render_to_image(&world, &input).unwrap();
        let pixels = readback.read(&gpu, &output);
        renderer.poll_gpu().unwrap();
        renderer.check_errors().unwrap();
        (pixels, report.work)
    };

    // Frame 0: FullPbr scalar map is pinned at mip 0 immediately on first pack;
    // streamable albedo loads tail first (Blue, 0 blank frames!).
    let (px0, _) = render_frame(&mut renderer, 0);
    assert_eq!(
        renderer.image_resident_base_mip(scalar_hash),
        Some(0),
        "FullPbr ScalarPacker must pin scalar maps at full resolution (mip 0)"
    );
    assert_eq!(scalar_mip0_decodes.load(Ordering::Relaxed), 1);
    let left0 = px0[(150 * 600 + 150) as usize];
    assert!(
        left0[2] > left0[1].saturating_add(60) && left0[2] > left0[0].saturating_add(60),
        "cold streamable albedo should render tail Blue without blank white frame, got {left0:?}"
    );

    // Frame 1: Gpu3dPass::collect_mip_demands promotes both BaseOnly pixel art and close-up albedo
    // to mip 0; Frame 2 samples the newly committed mip-0 views after BindGroup invalidation!
    let _ = render_frame(&mut renderer, 1);
    assert_eq!(renderer.image_resident_base_mip(pixel_art_hash), Some(0));
    assert_eq!(pixel_art_mip0_decodes.load(Ordering::Relaxed), 1);
    assert_eq!(renderer.image_resident_base_mip(albedo_hash), Some(0));

    let (px2, _) = render_frame(&mut renderer, 2);
    let left2 = px2[(150 * 600 + 150) as usize];
    let right2 = px2[(150 * 600 + 450) as usize];
    assert!(
        left2[1] > left2[2].saturating_add(60) && left2[1] > left2[0].saturating_add(60),
        "promoted albedo must sample mip-0 Green after BindGroup invalidation, got {left2:?}"
    );
    assert!(
        right2[0] > 200 && right2[1] < 20,
        "BaseOnly pixel art must sample mip-0 Red, got {right2:?}"
    );

    // Frame 3 (steady state): ZERO new GPU textures created!
    let (_, work3) = render_frame(&mut renderer, 3);
    assert_eq!(
        work3.created_texture_calls, 0,
        "settled 3D scene must perform 0 steady-state GPU texture allocations"
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pbr_tier2_streamable_tail_resident_image_reused_by_scalar_packer_promotes_cleanly() {
    use nara_asset::image::{
        ImageContentHash, ImageFlags, ImageMipLoadError, ImageMipProvider,
        StreamableImageDescriptor,
    };
    use nara_render_core::gpu::{MipStreamingConfig, RenderMemoryBudget};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ColorProvider {
        levels: Vec<Vec<u8>>,
        mip0_decodes: Arc<AtomicUsize>,
    }
    impl ImageMipProvider for ColorProvider {
        fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            if level == 0 {
                self.mip0_decodes.fetch_add(1, Ordering::Relaxed);
            }
            self.levels
                .get(level as usize)
                .cloned()
                .ok_or(ImageMipLoadError::OutOfRange {
                    level,
                    count: self.levels.len() as u32,
                })
        }
    }

    let extent_tex = ImageExtent::new(256, 256);
    let mip_count = extent_tex.mip_level_count();
    let tail_base = 2; // 64x64 Blue tail, 256x256 White mip 0
    let mut levels = Vec::with_capacity(mip_count as usize);
    for level in 0..mip_count {
        let ext = extent_tex.mip_extent(level).unwrap();
        let c = if level == 0 {
            [255, 255, 255, 255]
        } else {
            [0, 0, 255, 255]
        };
        levels.push(c.repeat(ext.pixel_count() as usize));
    }
    let mut tail_pixels = Vec::new();
    for bytes in &levels[tail_base as usize..] {
        tail_pixels.extend_from_slice(bytes);
    }
    let mip0_decodes = Arc::new(AtomicUsize::new(0));
    let stable_id = ImageContentHash::for_streamable(
        extent_tex,
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        ImageFlags::empty(),
        mip_count,
        *blake3::hash(b"shared-tail-then-scalar").as_bytes(),
        b"shared-tail-then-scalar",
    );
    let shared_img = ImageAsset::from_streamable(
        StreamableImageDescriptor::new(
            extent_tex,
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            ImageFlags::empty(),
            mip_count,
            tail_base,
            stable_id,
            tail_pixels,
            Arc::new(ColorProvider {
                levels,
                mip0_decodes: Arc::clone(&mip0_decodes),
            }),
        )
        .unwrap(),
    );
    let shared_hash = shared_img.content_hash();

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .expect("native WGPU adapter");
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();

    let extent = Extent2d::new(128, 128).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget {
        mip_streaming: MipStreamingConfig::minimal_test(),
        ..RenderMemoryBudget::desktop()
    });
    let camera = world.spawn(Camera::pbr_3d()).id();
    world.spawn(nara_render_3d::AmbientLight {
        color: Color::WHITE,
        intensity: 0.9,
    });
    let product = AssetProductRef::from_bytes([94; 32]).unwrap();
    let handle = world
        .get_resource_or_init::<AssetServer>()
        .reserve_product::<ImageAsset>(product)
        .unwrap();
    world
        .get_resource_or_init::<Assets<ImageAsset>>()
        .insert(handle, shared_img);

    let quad_mesh = {
        let half = Vec2::new(0.25, 0.25);
        let positions = [
            -half,
            Vec2::new(half.x, -half.y),
            half,
            Vec2::new(-half.x, half.y),
        ];
        Arc::new(
            MeshAsset::new(
                positions.map(|p| p.extend(0.0)).to_vec(),
                vec![0, 1, 2, 0, 2, 3],
                MeshAttributes {
                    normals: Some(vec![Vec3::Z; 4]),
                    tex_coords_0: Some(vec![Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO]),
                    ..Default::default()
                },
            )
            .unwrap(),
        )
    };

    // Frame 0: render as a small distant/ordinary Unlit albedo so the image mounts as tail-resident
    // (resident_base_mip == 2) in GpuImageCache!
    let quad_entity = world
        .spawn((
            Mesh3d::from_mesh(Arc::clone(&quad_mesh)),
            pose(Vec3::new(0.0, 0.0, -3.0), 0.0),
            InheritedVisibility::VISIBLE,
            material(Material3dDescriptor {
                base_color: Color::WHITE,
                base_color_texture: Some(TextureBinding3d {
                    texture: product.into(),
                    sampler: SamplerDescriptor::LINEAR_CLAMP,
                    uv_set: TextureUvSet::Uv0,
                    uv_transform: UvTransform2d::IDENTITY,
                }),
                shading_model: ShadingModel3d::Unlit,
                ..Default::default()
            }),
        ))
        .id();

    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: RenderLayers::DEFAULT.mask(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: PROJECTION
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();

    let p0 = build_image_render_frame_packet(generation, 0, &views, image)
        .unwrap()
        .unwrap();
    let _ = renderer
        .render_to_image(&world, &RenderInput::capture(&world, p0))
        .unwrap();
    assert_eq!(renderer.image_resident_base_mip(shared_hash), Some(2));
    assert_eq!(mip0_decodes.load(Ordering::Relaxed), 0);

    // Now bind the SAME tail-resident streamable image as a FullPbr scalar map (`clearcoat_texture`),
    // forcing ScalarPacker -> `sampled_image_full_res`.
    world
        .entity_mut(quad_entity)
        .insert(material(Material3dDescriptor {
            base_color: Color::WHITE,
            metallic: 0.0,
            roughness: 1.0,
            clearcoat_factor: 1.0,
            clearcoat_texture: Some(TextureBinding3d {
                texture: product.into(),
                sampler: SamplerDescriptor::LINEAR_CLAMP,
                uv_set: TextureUvSet::Uv0,
                uv_transform: UvTransform2d::IDENTITY,
            }),
            ..Default::default()
        }));

    // Frame 1 (and at most Frame 2): promotes cleanly to mip 0 and SUCCEEDS with zero livelock!
    let mut succeeded = false;
    for frame in 1..=3 {
        let pkt = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        match renderer.render_to_image(&world, &RenderInput::capture(&world, pkt)) {
            Ok(_) => {
                succeeded = true;
                break;
            }
            Err(nara_render_core::gpu::WgpuRenderError::TargetsBusy) => continue,
            Err(other) => panic!("unexpected error promoting tail image for ScalarPacker: {other}"),
        }
    }
    assert!(
        succeeded,
        "ScalarPacker must promote already tail-resident streamable image without TargetsBusy livelock"
    );
    assert_eq!(renderer.image_resident_base_mip(shared_hash), Some(0));
    assert_eq!(mip0_decodes.load(Ordering::Relaxed), 1);
    renderer.check_errors().unwrap();
}

#[test]
#[cfg(feature = "shader-reflect")]
#[ignore = "requires a native WGPU adapter"]
fn pbr_tier2_streamable_custom_material_texture_promotes_and_invalidates_bind_group() {
    use nara_asset::image::{
        ImageContentHash, ImageFlags, ImageMipLoadError, ImageMipProvider,
        StreamableImageDescriptor,
    };
    use nara_render_3d::ShaderMaterial3d;
    use nara_render_core::gpu::{MipStreamingConfig, RenderMemoryBudget};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ColorProvider {
        levels: Vec<Vec<u8>>,
        mip0_decodes: Arc<AtomicUsize>,
    }
    impl ImageMipProvider for ColorProvider {
        fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            if level == 0 {
                self.mip0_decodes.fetch_add(1, Ordering::Relaxed);
            }
            self.levels
                .get(level as usize)
                .cloned()
                .ok_or(ImageMipLoadError::OutOfRange {
                    level,
                    count: self.levels.len() as u32,
                })
        }
    }

    let extent_tex = ImageExtent::new(256, 256);
    let mip_count = extent_tex.mip_level_count();
    let tail_base = 2; // 64x64 Blue tail, 256x256 Red mip 0
    let mut levels = Vec::with_capacity(mip_count as usize);
    for level in 0..mip_count {
        let ext = extent_tex.mip_extent(level).unwrap();
        let c = if level == 0 {
            [255, 0, 0, 255]
        } else {
            [0, 0, 255, 255]
        };
        levels.push(c.repeat(ext.pixel_count() as usize));
    }
    let mut tail_pixels = Vec::new();
    for bytes in &levels[tail_base as usize..] {
        tail_pixels.extend_from_slice(bytes);
    }
    let mip0_decodes = Arc::new(AtomicUsize::new(0));
    let stable_id = ImageContentHash::for_streamable(
        extent_tex,
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        ImageFlags::empty(),
        mip_count,
        *blake3::hash(b"custom-mat-streamable").as_bytes(),
        b"custom-mat-streamable",
    );
    let custom_img = ImageAsset::from_streamable(
        StreamableImageDescriptor::new(
            extent_tex,
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            ImageFlags::empty(),
            mip_count,
            tail_base,
            stable_id,
            tail_pixels,
            Arc::new(ColorProvider {
                levels,
                mip0_decodes: Arc::clone(&mip0_decodes),
            }),
        )
        .unwrap(),
    );
    let custom_hash = custom_img.content_hash();

    let mut custom = ShaderMaterial3d::from_wgsl_with_options(
        r"
        @group(3) @binding(4) var custom_tex: texture_2d<f32>;
        @group(3) @binding(5) var custom_sampler: sampler;
        fn lighting_custom(input: LightingCustomInput) -> vec3f {
            let c = textureSampleLevel(custom_tex, custom_sampler, vec2f(0.5, 0.5), 0.0);
            return c.rgb + input.shaded_color * 0.0;
        }
        ",
        nara_render_3d::Material3dOptions {
            tier: nara_render_3d::MaterialLayoutTier::UnlitCustom,
            ..Default::default()
        },
    )
    .unwrap();
    custom
        .set_custom_texture(4, nara_asset::TextureRef::inline(custom_img))
        .unwrap();
    custom
        .set_custom_sampler(5, SamplerDescriptor::LINEAR_CLAMP)
        .unwrap();

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .expect("native WGPU adapter");
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();

    let extent = Extent2d::new(300, 300).unwrap();
    let readback = ImageReadback::new(&gpu, extent);
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget {
        mip_streaming: MipStreamingConfig::minimal_test(),
        ..RenderMemoryBudget::desktop()
    });
    let camera = world.spawn(Camera::pbr_3d()).id();

    let half = Vec2::new(1.5, 1.5);
    let positions = [
        -half,
        Vec2::new(half.x, -half.y),
        half,
        Vec2::new(-half.x, half.y),
    ];
    let mesh = Arc::new(
        MeshAsset::new(
            positions.map(|p| p.extend(0.0)).to_vec(),
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                normals: Some(vec![Vec3::Z; 4]),
                tex_coords_0: Some(vec![Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO]),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    world.spawn((
        Mesh3d::from_mesh(mesh),
        pose(Vec3::new(0.0, 0.0, -3.0), 0.0),
        InheritedVisibility::VISIBLE,
        custom,
    ));

    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: RenderLayers::DEFAULT.mask(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: PROJECTION
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();

    let render_center = |renderer: &mut Renderer, frame: u64| {
        let pkt = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let (out, report) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, pkt))
            .unwrap();
        let px = readback.read(&gpu, &out);
        renderer.poll_gpu().unwrap();
        renderer.check_errors().unwrap();
        (px[(150 * 300 + 150) as usize], report.work)
    };

    // Frame 0: custom pipeline compiles & mounts Blue tail; record_draw_mip_demands emits mip 0.
    // Allow 1-2 warmup frames if custom pipeline validation completes asynchronously.
    let mut saw_mip0_red = false;
    for frame in 0..8 {
        let (center, _) = render_center(&mut renderer, frame);
        if renderer.image_resident_base_mip(custom_hash) == Some(0)
            && center[0] > 200
            && center[2] < 20
        {
            saw_mip0_red = true;
            break;
        }
    }
    assert!(
        saw_mip0_red,
        "custom ShaderMaterial3d streamable texture must promote to mip 0 and immediately invalidate PreparedResources & CustomBindings"
    );
    assert_eq!(mip0_decodes.load(Ordering::Relaxed), 1);

    // Steady state after promotion: 0 new texture creations.
    let (_, steady) = render_center(&mut renderer, 9);
    assert_eq!(steady.created_texture_calls, 0);
}

#[test]
#[ignore = "requires a headless Metal or Vulkan adapter"]
fn stock_ao_attenuates_only_indirect_radiance_and_preserves_mask_coverage() {
    use nara_render_3d::{AmbientLight, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
    let mut fixture = Fixture::new(false, 16);
    for indirect in [false, true] {
        let light = if indirect {
            fixture
                .world
                .spawn(AmbientLight {
                    color: Color::WHITE,
                    intensity: 0.6,
                })
                .id()
        } else {
            fixture
                .world
                .spawn((
                    DirectionalLight {
                        color: Color::WHITE,
                        intensity: 1.5,
                        shadows_enabled: false,
                    },
                    pose(Vec3::ZERO, 0.),
                ))
                .id()
        };
        for vertex in [false, true] {
            let mut sample = |ao: f32| {
                let alpha = if vertex { ao } else { 1. };
                let mesh = MeshAsset::new(
                    vec![Vec3::new(-1., -1., 0.), Vec3::new(1., -1., 0.), Vec3::Y],
                    vec![0, 1, 2],
                    MeshAttributes {
                        normals: Some(vec![Vec3::Z; 3]),
                        colors: Some(vec![Vec4::new(1., 1., 1., alpha); 3]),
                        ..Default::default()
                    },
                )
                .unwrap();
                let instance = MultiMesh3dInstance {
                    custom: Vec4::X * if vertex { 1. } else { ao },
                    ..Default::default()
                };
                let mut multi = MultiMesh3d::from_mesh(
                    mesh,
                    MultiMesh3dInstances::new(vec![instance]).unwrap(),
                );
                multi.material = Some(
                    StandardMaterial::matte(Color::WHITE, 1.)
                        .alpha_mode(AlphaMode::Mask { cutoff: 0.5 })
                        .use_vertex_colors(true)
                        .vertex_alpha_as_ao(vertex)
                        .instance_custom_x_as_ao(!vertex)
                        .0,
                );
                let entity = fixture
                    .world
                    .spawn((
                        multi,
                        pose(Vec3::NEG_Z * 3., 0.),
                        InheritedVisibility::VISIBLE,
                    ))
                    .id();
                let name = format!("stock-ao-indirect-{indirect}-vertex-{vertex}-{ao}");
                let pixels = fixture.render(MsaaSamples::Off, &name, false);
                fixture.world.despawn(entity);
                let [r, g, b, a] = fixture.pixel(&pixels, SIDE / 2, SIDE / 2);
                assert_eq!(a, 255);
                Color::from_srgb_u8(r, g, b, a).r
            };
            let neutral = sample(1.);
            let shaded = sample(0.25);
            let ratio = shaded / neutral;
            let expected = if indirect { 0.25 } else { 1. };
            eprintln!(
                "indirect={indirect} vertex={vertex} linear={shaded}/{neutral} ratio={ratio}"
            );
            assert!((0.1..0.95).contains(&neutral));
            assert!(
                (ratio - expected).abs() < 0.025,
                "ratio {ratio} vs {expected}"
            );
        }
        fixture.world.despawn(light);
    }
}

#[test]
#[ignore = "requires a headless Metal or Vulkan adapter"]
fn grid_e8_kit_mirror_preserves_bitangent_and_double_reflection_restores_winding() {
    use nara_core::Affine3A;
    use nara_render_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
    let mut f = Fixture::new(false, 16);
    // Grazing light from +Y. A reversed bitangent points the normal away from it.
    f.world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 2.,
            shadows_enabled: false,
        },
        GlobalTransform::from_transform(Transform {
            rotation: Quat::from_rotation_x(-PI / 3.),
            ..Default::default()
        }),
    ));
    let normal = f.map(211, &[[128, 230, 204, 255]]);
    let mut sample = |parent: f32, instance: f32, handedness: f32| {
        let mesh = MeshAsset::new(
            vec![
                Vec3::new(-0.9, -0.8, 0.),
                Vec3::new(-0.1, -0.8, 0.),
                Vec3::new(-0.5, 0.8, 0.),
            ],
            vec![0, 1, 2],
            MeshAttributes {
                normals: Some(vec![Vec3::Z; 3]),
                tangents: Some(vec![Vec3::X.extend(handedness); 3]),
                tex_coords_0: Some(vec![Vec2::ZERO, Vec2::X, Vec2::new(0.5, 1.)]),
                ..Default::default()
            },
        )
        .unwrap();
        let record = MultiMesh3dInstance {
            transform: Affine3A::from_scale(Vec3::new(instance, 1., 1.)),
            custom: Vec4::X,
            ..Default::default()
        };
        let mut multi =
            MultiMesh3d::from_mesh(mesh, MultiMesh3dInstances::new(vec![record]).unwrap());
        multi.material = Some(
            StandardMaterial::default()
                .normal_map(normal.clone())
                .instance_custom_x_as_ao(true)
                .0,
        );
        let e = f
            .world
            .spawn((
                multi,
                GlobalTransform::from_transform(Transform {
                    scale: Vec3::new(parent, 1., 1.),
                    ..Transform::from_xyz(0., 0., -3.)
                }),
                InheritedVisibility::VISIBLE,
            ))
            .id();
        let name = format!("grid-e8-kit-{parent}-{instance}-{handedness}");
        let pixels = f.render(MsaaSamples::Off, &name, false);
        f.world.despawn(e);
        [16, 48].map(|x| f.pixel(&pixels, x, 32)[0])
    };
    let [lit, empty] = sample(1., 1., 1.);
    let [wrong, _] = sample(1., 1., -1.);
    let [left, mirrored] = sample(1., -1., 1.);
    let [restored, right] = sample(-1., -1., 1.);
    assert!(lit > 100 && wrong < lit / 3, "lit={lit} wrong={wrong}");
    assert!(empty < 3 && left < 3 && right < 3);
    assert!(
        lit.abs_diff(mirrored) <= 3 && lit.abs_diff(restored) <= 3,
        "lit={lit} mirrored={mirrored} restored={restored}"
    );
}

#[test]
#[ignore = "requires a headless Metal or Vulkan adapter"]
fn grid_e8_terrain_vertex_ao_multiplies_packed_orm_occlusion() {
    use nara_render_3d::AmbientLight;
    let mut f = Fixture::new(false, 16);
    f.world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.6,
    });
    // Fixture vertices carry 0.25 alpha. Leave RGB tint disabled as on terrain.
    let panel = f.mesh(Vec2::splat(0.8), Vec3::NEG_Z * 3., 0., Default::default());
    let mut sample = |red: u8, vertex: bool| {
        let orm = f.map(red, &[[red, 255, 0, 255]]);
        f.update(
            panel,
            Material3dDescriptor {
                vertex_alpha_as_ao: vertex,
                metallic_roughness_texture: Some(orm.clone()),
                occlusion_texture: Some(orm),
                ..Default::default()
            },
        );
        let pixels = f.render(
            MsaaSamples::Off,
            &format!("grid-e8-orm-{red}-{vertex}"),
            false,
        );
        let [r, g, b, a] = f.pixel(&pixels, 32, 32);
        Color::from_srgb_u8(r, g, b, a).r
    };
    let reference = sample(255, false);
    assert!((0.1..0.95).contains(&reference));
    for (red, vertex, expected) in [(128, false, 0.5), (255, true, 0.25), (128, true, 0.125)] {
        let ratio = sample(red, vertex) / reference;
        assert!(
            (ratio - expected).abs() < 0.02,
            "orm={red} vertex={vertex} ratio={ratio} expected={expected}"
        );
    }
}
