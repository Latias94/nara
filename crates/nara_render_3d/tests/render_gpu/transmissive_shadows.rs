use std::{path::PathBuf, sync::Arc};

use nara_asset::{
    AssetProductRef, AssetServer, Assets,
    image::{
        AddressMode, ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor,
    },
    model::{
        AlphaMode, Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes,
        TextureBinding3d, TextureUvSet, UvTransform2d,
    },
};
use nara_core::{Color, Mat4, Quat, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    Camera, CameraProjection, DirectionalLight, Gpu3dPass, Mesh3d, MsaaSamples, NotShadowCaster,
    PointLight, ShadowConfig3d, SpotLight, StandardMaterial, geometry,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, GpuDeviceRequirements, RenderInput, Renderer},
};
use nara_render_host::{OffscreenRunner, write_rgba8_png};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};

use crate::common::ImageReadback;

const SIDE: u32 = 128;
const CASTER_DEPTH: f32 = -3.0;
const WALL_DEPTH: f32 = -6.0;
const LIGHT_SLOPE: f32 = 0.6;
const LIGHT_POSITION: Vec3 = Vec3::new(-1.2, 0.0, -1.0);
const CASTER_HALF: Vec2 = Vec2::new(0.65, 0.8);
const WALL_CENTER: Vec3 = Vec3::new(1.8, 0.0, WALL_DEPTH);
const LIGHTS: [Light; 3] = [Light::Directional, Light::Point, Light::Spot];

#[derive(Clone, Copy, Debug)]
enum Light {
    Directional,
    Point,
    Spot,
}

impl Light {
    fn spawn(self, world: &mut World) -> Entity {
        match self {
            Self::Directional => world.spawn((
                DirectionalLight {
                    intensity: 1.5,
                    shadows_enabled: true,
                    ..Default::default()
                },
                global(Vec3::ZERO, Quat::from_rotation_y(-LIGHT_SLOPE.atan())),
            )),
            Self::Point => world.spawn((
                PointLight {
                    intensity: 90.0,
                    range: 20.0,
                    shadows_enabled: true,
                    ..Default::default()
                },
                global(LIGHT_POSITION, Quat::IDENTITY),
            )),
            Self::Spot => world.spawn((
                SpotLight {
                    intensity: 90.0,
                    range: 20.0,
                    shadows_enabled: true,
                    ..Default::default()
                },
                global(LIGHT_POSITION, Quat::IDENTITY),
            )),
        }
        .id()
    }

    fn wall_at(self, uv: Vec2) -> Vec3 {
        let caster =
            ((uv * Vec2::new(2.0, -2.0) + Vec2::new(-1.0, 1.0)) * CASTER_HALF).extend(CASTER_DEPTH);
        match self {
            Self::Directional => caster + Vec3::new(LIGHT_SLOPE, 0.0, -1.0) * 3.0,
            Self::Point | Self::Spot => {
                LIGHT_POSITION
                    + (caster - LIGHT_POSITION)
                        * ((WALL_DEPTH - LIGHT_POSITION.z) / (CASTER_DEPTH - LIGHT_POSITION.z))
            }
        }
    }
}

struct Fixture {
    world: World,
    gpu: GpuContext,
    renderer: Renderer,
    readback: ImageReadback,
    image: RenderImagePacket,
    view: ExtractedView,
    generation: RenderFrameSourceGeneration,
    frame: u64,
    caster: Entity,
}

impl Fixture {
    fn new() -> Self {
        let gpu = OffscreenRunner::request_gpu(
            Some(if cfg!(target_os = "macos") {
                wgpu::Backends::METAL
            } else {
                wgpu::Backends::VULKAN
            }),
            Some(GpuDeviceRequirements {
                required_limits: wgpu::Limits {
                    max_sampled_textures_per_shader_stage: 14,
                    max_samplers_per_shader_stage: 9,
                    ..Default::default()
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
        let limits = gpu.device().limits();
        assert_eq!(limits.max_sampled_textures_per_shader_stage, 14);
        assert_eq!(limits.max_samplers_per_shader_stage, 9);
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(
                nara_render_core::ViewPipelineId::RENDER_3D,
                Gpu3dPass::default(),
            )
            .unwrap();
        let extent = Extent2d::new(SIDE, SIDE).unwrap();
        let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
            .unwrap()
            .with_post_process_mode(PostProcessMode::Disabled);
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let mut world = World::new();
        world.insert_resource(ShadowConfig3d {
            cascade_resolution: 512,
            local_shadow_budget: 6,
            local_shadow_resolution: 512,
            ..Default::default()
        });
        let camera = world
            .spawn(Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        msaa: MsaaSamples::Off,
                        ..Default::default()
                    },
                ),

                ..Camera::pbr_3d()
            })
            .id();
        let view = ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            order: 0,
            viewport,
            mapping: camera_mapping(viewport, 0.0),
            load: ViewLoadOp::Clear(Color::BLACK),
        };
        world.spawn((
            Mesh3d::from_mesh(geometry::quad(Vec2::splat(6.0)).unwrap()),
            global(WALL_CENTER, Quat::IDENTITY),
            InheritedVisibility::VISIBLE,
            NotShadowCaster,
        ));
        let uv0 = vec![Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO];
        let caster = world
            .spawn((
                Mesh3d::from_mesh(Arc::new(
                    MeshAsset::new(
                        vec![
                            (-CASTER_HALF).extend(0.0),
                            Vec2::new(CASTER_HALF.x, -CASTER_HALF.y).extend(0.0),
                            CASTER_HALF.extend(0.0),
                            Vec2::new(-CASTER_HALF.x, CASTER_HALF.y).extend(0.0),
                        ],
                        vec![0, 1, 2, 0, 2, 3],
                        MeshAttributes {
                            normals: Some(vec![Vec3::Z; 4]),
                            tex_coords_1: Some(
                                uv0.iter().map(|uv| Vec2::new(1.0 - uv.x, uv.y)).collect(),
                            ),
                            tex_coords_0: Some(uv0),
                            ..Default::default()
                        },
                    )
                    .unwrap(),
                )),
                global(Vec3::Z * CASTER_DEPTH, Quat::IDENTITY),
                InheritedVisibility::VISIBLE,
            ))
            .id();
        Self {
            world,
            readback: ImageReadback::new(&gpu, extent),
            gpu,
            renderer,
            image,
            view,
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            frame: 0,
            caster,
        }
    }

    fn texture(&mut self, id: u8, width: u32, height: u32, texels: &[[u8; 4]]) -> TextureBinding3d {
        let image = AssetProductRef::from_bytes([id; 32]).unwrap();
        let handle = self
            .world
            .get_resource_or_init::<AssetServer>()
            .reserve_product::<ImageAsset>(image)
            .unwrap();
        let asset = ImageAsset::new(
            ImageExtent::new(width, height),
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

    fn render(&mut self, material: Material3dDescriptor, casts: bool, yaw: f32) -> Vec<[u8; 4]> {
        let mut caster = self.world.entity_mut(self.caster);
        caster.insert(StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(material).unwrap(),
        )));
        if casts {
            caster.remove::<NotShadowCaster>();
        } else {
            caster.insert(NotShadowCaster);
        }
        self.view.mapping = camera_mapping(self.view.viewport, yaw);
        let mut views = ExtractedViews::default();
        views.push(self.view);
        let packet =
            build_image_render_frame_packet(self.generation, self.frame, &views, self.image)
                .unwrap()
                .unwrap();
        self.frame += 1;
        let input = RenderInput::capture(&self.world, packet);
        let (output, _) = self.renderer.render_to_image(&self.world, &input).unwrap();
        let pixels = self.readback.read(&self.gpu, &output);
        self.renderer.check_errors().unwrap();
        pixels
    }

    fn sample(&self, pixels: &[[u8; 4]], point: Vec3) -> u8 {
        let pixel = self.view.world_to_viewport_3d(point).unwrap();
        pixels[(pixel.y as u32 * SIDE + pixel.x as u32) as usize][0]
    }
}

fn camera_mapping(viewport: ViewportRect, yaw: f32) -> nara_render_core::ViewMapping {
    let rotation = Quat::from_rotation_y(yaw);
    let pose = Mat4::from_rotation_translation(rotation, WALL_CENTER + rotation * Vec3::Z * 6.0);
    CameraProjection::Orthographic {
        zoom: 1.0,
        height: 4.0,
        near: 0.1,
        far: 12.0,
    }
    .view_mapping(pose, viewport)
    .unwrap()
    .into()
}

fn global(translation: Vec3, rotation: Quat) -> GlobalTransform {
    GlobalTransform::from_transform(Transform {
        rotation,
        ..Transform::from_translation(translation)
    })
}

fn capture(name: &str, light: Light, pixels: &[[u8; 4]]) {
    if let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") {
        let path = PathBuf::from(directory).join(format!("{name}-{light:?}-vulkan.png"));
        write_rgba8_png(path, SIDE, SIDE, bytemuck::cast_slice(pixels)).unwrap();
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn shared_local_shadow_coverage_is_independent_of_taa_camera_order() {
    use nara_render_3d::{TaaSettings, TemporalJitter3d};
    use nara_render_core::{ViewPipelineId, gpu::HdrSettings, graph::PassId};

    let mut fixture = Fixture::new();
    nara_post_process_3d::register_camera_post_process(
        fixture.renderer.passes_mut(),
        ViewPipelineId::RENDER_3D,
    )
    .unwrap();
    Light::Point.spawn(&mut fixture.world);
    fixture
        .world
        .entity_mut(fixture.view.camera_entity)
        .insert(HdrSettings::linear());
    let temporal = fixture
        .world
        .spawn((
            Camera::pbr_3d(),
            HdrSettings::linear(),
            TaaSettings {
                sharpen_strength: 0.0,
                ..Default::default()
            },
            TemporalJitter3d {
                enabled: false,
                ..Default::default()
            },
        ))
        .id();
    let product = AssetProductRef::from_bytes([5; 32]).unwrap();
    let handle = fixture
        .world
        .get_resource_or_init::<AssetServer>()
        .reserve_product::<ImageAsset>(product)
        .unwrap();
    let size = ImageExtent::new(256, 256);
    let mut bytes = Vec::new();
    for level in 0..size.mip_level_count() {
        let alpha = if level % 2 == 0 { 255 } else { 0 };
        for _ in 0..size.mip_extent(level).unwrap().pixel_count() {
            bytes.extend([128, 128, 128, alpha]);
        }
    }
    fixture
        .world
        .get_resource_or_init::<Assets<ImageAsset>>()
        .insert(
            handle,
            ImageAsset::with_mips(
                size,
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                size.mip_level_count(),
                bytes,
            )
            .unwrap(),
        );
    let material = Material3dDescriptor {
        alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
        base_color_texture: Some(TextureBinding3d {
            texture: (product).into(),
            sampler: SamplerDescriptor::LINEAR_CLAMP,
            uv_set: TextureUvSet::Uv0,
            uv_transform: UvTransform2d::IDENTITY,
        }),
        ..Default::default()
    };
    fixture
        .world
        .entity_mut(fixture.caster)
        .insert(StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(material).unwrap(),
        )));
    let extent = Extent2d::new(SIDE * 2, SIDE).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let readback = ImageReadback::new(&fixture.gpu, extent);
    let views = [fixture.view.camera_entity, temporal]
        .into_iter()
        .enumerate()
        .map(|(index, camera)| {
            let viewport = ViewportRect::new(index as u32 * SIDE, 0, SIDE, SIDE).unwrap();
            ExtractedView {
                load: ViewLoadOp::ClearViewport(Color::BLACK),
                ..ExtractedView::from_camera(
                    RenderViewId::try_acquire().unwrap(),
                    camera,
                    nara_render_core::RenderLayerMask::DEFAULT,
                    RenderTarget::Image(image.image()),
                    viewport,
                    camera_mapping(viewport, 0.0),
                    index as i32,
                    None,
                )
            }
        })
        .collect::<Vec<_>>();
    let mut renders = Vec::new();
    for (frame, order) in [[0, 1], [1, 0]].into_iter().enumerate() {
        let mut extracted = ExtractedViews::default();
        for (index, view_index) in order.into_iter().enumerate() {
            let mut view = views[view_index];
            view.order = index as i32;
            extracted.push(view);
        }
        let packet =
            build_image_render_frame_packet(fixture.generation, frame as u64, &extracted, image)
                .unwrap()
                .unwrap();
        let (output, report) = fixture
            .renderer
            .render_to_image(
                &fixture.world,
                &RenderInput::capture(&fixture.world, packet.clone()),
            )
            .unwrap();
        let passes = report.pass_ids(packet.target());
        assert_eq!(
            passes
                .iter()
                .filter(|&&pass| pass == PassId("3d.shadow_atlas"))
                .count(),
            1
        );
        assert_eq!(
            passes
                .iter()
                .filter(|&&pass| pass == PassId("nara.reconstruct"))
                .count(),
            1
        );
        let pixels = readback.read(&fixture.gpu, &output);
        renders.push(
            pixels
                .as_chunks::<{ (2 * SIDE) as usize }>()
                .0
                .iter()
                .flat_map(|row| row[..SIDE as usize].iter().copied())
                .collect::<Vec<_>>(),
        );
    }
    assert!(renders[0].iter().any(|pixel| pixel[0] > 16));
    capture("shadow-atlas-taa-first", Light::Point, &renders[1]);
    assert_eq!(renders[0], renders[1]);
    fixture.renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn transmissive_casters_preserve_alpha_holes_and_textured_blockers() {
    let mut fixture = Fixture::new();
    let mut transmission = fixture.texture(
        1,
        4,
        1,
        &[
            [0, 255, 255, 255],
            [0, 255, 255, 255],
            [0, 255, 255, 255],
            [255, 0, 0, 0],
        ],
    );
    transmission.uv_set = TextureUvSet::Uv1;
    transmission.uv_transform.offset.x = 0.25;
    transmission.sampler.address_mode_u = AddressMode::Repeat;
    let base = fixture.texture(2, 1, 2, &[[255, 255, 255, 0], [255, 255, 255, 255]]);
    let opaque = Material3dDescriptor {
        double_sided: true,
        ..Default::default()
    };
    let clear = Material3dDescriptor {
        transmission_factor: 1.0,
        ior: 1.0,
        ..opaque.clone()
    };
    let patterned = Material3dDescriptor {
        transmission_texture: Some(transmission),
        ..clear.clone()
    };
    let masked = Material3dDescriptor {
        base_color_texture: Some(base),
        alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
        ..patterned.clone()
    };
    for light in LIGHTS {
        let entity = light.spawn(&mut fixture.world);
        let clear_uv = Vec2::new(0.375, 0.65);
        let frame_uv = Vec2::new(0.625, 0.65);
        let hole_uv = Vec2::new(0.625, 0.35);
        let lit = fixture.render(opaque.clone(), false, 0.0);
        let solid = fixture.render(opaque.clone(), true, 0.0);
        let open = fixture.render(clear.clone(), true, 0.0);
        let textured = fixture.render(patterned.clone(), true, 0.0);
        let cutout = fixture.render(masked.clone(), true, 0.0);
        let sample = |pixels: &[[u8; 4]], uv| fixture.sample(pixels, light.wall_at(uv));
        for (uv, passes_light) in [(clear_uv, true), (frame_uv, false), (hole_uv, false)] {
            let reference = sample(&lit, uv);
            let umbra = sample(&solid, uv);
            assert!(
                reference > 80 && umbra < reference / 3,
                "{light:?} {uv}: {reference} {umbra}"
            );
            assert!(
                sample(&open, uv).abs_diff(reference) <= 3,
                "{light:?} {uv}: clear glass"
            );
            let expected = if passes_light { reference } else { umbra };
            assert!(
                sample(&textured, uv).abs_diff(expected) <= 3,
                "{light:?} {uv}: transmission map"
            );
            let expected = if uv == hole_uv { reference } else { expected };
            assert!(
                sample(&cutout, uv).abs_diff(expected) <= 3,
                "{light:?} {uv}: alpha mask"
            );
        }
        capture("transmissive-shadow", light, &cutout);
        fixture.world.despawn(entity);
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn occlusion_dither_shadows_are_opt_in_for_cascades_and_local_tiles() {
    use nara_render_data_3d::{OcclusionFadeViewPolicy, ViewOcclusionFades3d};
    let mut fixture = Fixture::new();
    let view = fixture.view.id;
    let material = Material3dDescriptor {
        double_sided: true,
        ..Default::default()
    };
    for light in LIGHTS {
        let entity = light.spawn(&mut fixture.world);
        fixture
            .world
            .insert_resource(ViewOcclusionFades3d::default());
        let solid = fixture.render(material.clone(), true, 0.0);
        let lit = fixture.render(material.clone(), false, 0.0);
        fixture
            .world
            .resource_mut::<ViewOcclusionFades3d>()
            .set_view_fade(view, fixture.caster, 0.5);
        let excluded = fixture.render(material.clone(), true, 0.0);
        fixture
            .world
            .resource_mut::<ViewOcclusionFades3d>()
            .set_view_policy(
                view,
                OcclusionFadeViewPolicy {
                    affect_shadows: true,
                    ..Default::default()
                },
            );
        let faded = fixture.render(material.clone(), true, 0.0);
        let mean = |pixels: &[[u8; 4]]| {
            let mut sum = 0;
            for x in 0..12 {
                for y in 0..12 {
                    let uv = Vec2::splat(0.35) + Vec2::new(x as f32, y as f32) * 0.025;
                    sum += u32::from(fixture.sample(pixels, light.wall_at(uv)));
                }
            }
            sum / 144
        };
        let [dark, full, default, partial] = [&solid, &lit, &excluded, &faded].map(|p| mean(p));
        assert!(
            dark.abs_diff(default) <= 2 && partial > dark + 8 && partial + 5 < full,
            "{light:?} {dark}/{default}/{partial}/{full}"
        );
        fixture.world.despawn(entity);
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn shadow_parallax_tracks_the_light_ray_when_the_camera_turns() {
    let mut fixture = Fixture::new();
    let coverage = fixture.texture(1, 2, 1, &[[255, 255, 255, 0], [0, 255, 255, 255]]);
    let height = fixture.texture(2, 1, 1, &[[0, 255, 255, 255]]);
    let flat = Material3dDescriptor {
        alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
        base_color_texture: Some(coverage.clone()),
        ..Default::default()
    };
    let glass = Material3dDescriptor {
        transmission_factor: 1.0,
        transmission_texture: Some(coverage),
        ior: 1.0,
        ..Default::default()
    };
    for light in LIGHTS {
        let entity = light.spawn(&mut fixture.world);
        let shifted = light.wall_at(Vec2::new(0.37, 0.5));
        let hole = light.wall_at(Vec2::new(0.16, 0.5));
        for (name, flat) in [
            ("parallax-shadow", &flat),
            ("parallax-transmission-shadow", &glass),
        ] {
            let parallax = Material3dDescriptor {
                height_scale: 0.4,
                height_texture: Some(height.clone()),
                ..flat.clone()
            };
            for yaw in [0.0, 0.45] {
                let baseline = fixture.render(flat.clone(), true, yaw);
                let moved = fixture.render(parallax.clone(), true, yaw);
                let lit = fixture.sample(&baseline, shifted);
                let shadowed = fixture.sample(&moved, shifted);
                assert!(
                    lit > 80 && shadowed < lit / 3,
                    "{name} {light:?} yaw={yaw}: {lit} {shadowed}"
                );
                let hole_lit = fixture.sample(&baseline, hole);
                let hole_mapped = fixture.sample(&moved, hole);
                assert!(
                    hole_lit > 80 && hole_lit.abs_diff(hole_mapped) <= 3,
                    "{name} {light:?} yaw={yaw}: {hole_lit} {hole_mapped}"
                );
                if yaw != 0.0 {
                    capture(name, light, &moved);
                }
            }
        }
        fixture.world.despawn(entity);
    }
}
