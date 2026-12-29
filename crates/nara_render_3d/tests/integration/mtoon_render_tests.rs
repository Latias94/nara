use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use nara_asset::{
    BlendMode, TextureRef,
    image::{
        AddressMode, ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor,
    },
    model::{
        AlphaMode, MToonDescriptor, MToonOutlineWidthMode, Material3dAsset, Material3dDescriptor,
        ShadingModel3d, TextureBinding3d, TextureUvSet, UvTransform2d,
    },
};
use nara_core::{Affine3A, Color, LinearRgb, Mat4, Quat, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    AmbientLight, Camera, CameraProjection, DirectionalLight, FeatureDescriptor, FeatureHook,
    FeatureTextureRead, FeatureTextureWrite, Gpu3dPass, GpuDrivenConfig, GpuDrivenMode, Mesh3d,
    MsaaSamples, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage, StandardMaterial,
    TransparencyMode, ViewBlackboard, geometry,
};
#[cfg(feature = "shader-reflect")]
use nara_render_3d::{Material3dOptions, MaterialLayoutTier, ShaderMaterial3d};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameSourceGeneration,
    RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp,
    ViewportRect, build_image_render_frame_packet,
    gpu::{
        GpuContext, GpuDeviceRequirements, GraphResourceKey, PooledTextureDescriptor, RenderInput,
        RenderReport, Renderer, WgpuRenderError,
    },
    graph::PassId,
};
use nara_render_data::{
    MaterialAnimationTarget, MaterialParameterOverrides, MaterialParameterValue,
};
use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d};
use nara_render_host::{OffscreenRunner, write_rgba8_png};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};

use crate::common::ImageReadback;

struct MToonFixture {
    world: World,
    gpu: GpuContext,
    renderer: Renderer,
    readback: ImageReadback,
    image: RenderImagePacket,
    views: ExtractedViews,
    generation: RenderFrameSourceGeneration,
    frame: u64,
    camera: Entity,
    extent: Extent2d,
}

impl MToonFixture {
    fn new(width: u32, height: u32, projection: CameraProjection, clear: Color) -> Self {
        Self::with_pass(width, height, projection, clear, Gpu3dPass::default())
    }

    fn with_pass(
        width: u32,
        height: u32,
        projection: CameraProjection,
        clear: Color,
        pass: Gpu3dPass,
    ) -> Self {
        let gpu = OffscreenRunner::request_gpu(
            Some(if cfg!(target_os = "macos") {
                wgpu::Backends::METAL
            } else {
                wgpu::Backends::VULKAN
            }),
            Some(GpuDeviceRequirements {
                required_limits: wgpu::Limits::default(),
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
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
            .unwrap();
        let extent = Extent2d::new(width, height).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
            .unwrap()
            .with_post_process_mode(PostProcessMode::Disabled);
        let mut world = World::new();
        let camera = world.spawn(Camera::pbr_3d()).id();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: nara_render_3d::RenderLayers::DEFAULT.mask(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            order: 0,
            viewport,
            mapping: projection
                .view_mapping(Mat4::IDENTITY, viewport)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(clear),
        });
        Self {
            readback: ImageReadback::new(&gpu, extent),
            gpu,
            renderer,
            world,
            image,
            views,
            camera,
            extent,
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            frame: 0,
        }
    }

    fn render_with_report(
        &mut self,
        samples: MsaaSamples,
    ) -> (Vec<[u8; 4]>, RenderReport, RenderFrameTarget) {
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
        let pixels = self.readback.read(&self.gpu, &output);
        self.renderer.check_errors().unwrap();
        (pixels, report, target)
    }

    fn render(&mut self, samples: MsaaSamples) -> (Vec<[u8; 4]>, Vec<PassId>) {
        let (pixels, report, target) = self.render_with_report(samples);
        let passes = report.pass_ids(target).to_vec();
        (pixels, passes)
    }

    fn pixel(&self, pixels: &[[u8; 4]], x: u32, y: u32) -> [u8; 4] {
        pixels[(y * self.extent.width + x) as usize]
    }
}

fn mtoon_material(descriptor: Material3dDescriptor) -> StandardMaterial {
    StandardMaterial::from_asset(Arc::new(Material3dAsset::new(descriptor).unwrap()))
}

fn inline_binding(image: ImageAsset) -> TextureBinding3d {
    TextureBinding3d {
        texture: TextureRef::inline(image),
        sampler: SamplerDescriptor {
            address_mode_u: AddressMode::ClampToEdge,
            address_mode_v: AddressMode::ClampToEdge,
            ..SamplerDescriptor::LINEAR_CLAMP
        },
        uv_set: TextureUvSet::Uv0,
        uv_transform: UvTransform2d::IDENTITY,
    }
}

/// Procedural studio MatCap sphere map with a warm golden key softbox at upper-right
/// and a gentle lower bounce highlight.
fn studio_matcap_texture() -> TextureBinding3d {
    const SIDE: u32 = 64;
    let mut data = Vec::with_capacity((SIDE * SIDE * 4) as usize);
    for y in 0..SIDE {
        for x in 0..SIDE {
            let u = (x as f32 + 0.5) / SIDE as f32 * 2.0 - 1.0;
            let v = (y as f32 + 0.5) / SIDE as f32 * 2.0 - 1.0;
            let r2 = u * u + v * v;
            let (r, g, b) = if r2 <= 1.0 {
                // Warm golden key softbox at upper-right (u > 0, v < 0) + subtle warm bounce.
                let dx = u - 0.22;
                let dy = v + 0.24;
                let spot = (-(dx * dx + dy * dy) * 16.0).exp();
                let bounce = (-(u * u + (v - 0.45) * (v - 0.45)) * 10.0).exp() * 0.22;
                let intensity = (spot * 0.95 + bounce).clamp(0.0, 1.0);
                (intensity, intensity * 0.86, intensity * 0.48)
            } else {
                (0.0, 0.0, 0.0)
            };
            data.extend_from_slice(&[
                (r * 255.0).round() as u8,
                (g * 255.0).round() as u8,
                (b * 255.0).round() as u8,
                255,
            ]);
        }
    }
    let image = ImageAsset::new(
        ImageExtent::new(SIDE, SIDE),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        data,
    )
    .unwrap();
    inline_binding(image)
}

/// Vertical outline width mask (`G = 255` on the top hemisphere `v < 0.40`,
/// smooth linear taper across `0.40..0.56`, exact `G = 0` on the bottom hemisphere `v >= 0.56`).
fn tapered_outline_mask_texture() -> TextureBinding3d {
    const H: u32 = 64;
    let mut data = Vec::with_capacity((4 * H * 4) as usize);
    for y in 0..H {
        let v = (y as f32 + 0.5) / H as f32;
        let g = if v <= 0.40 {
            1.0
        } else if v >= 0.56 {
            0.0
        } else {
            1.0 - (v - 0.40) / 0.16
        };
        let byte = (g * 255.0).round() as u8;
        for _ in 0..4 {
            data.extend_from_slice(&[byte, byte, byte, 255]);
        }
    }
    let image = ImageAsset::new(
        ImageExtent::new(4, H),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        data,
    )
    .unwrap();
    inline_binding(image)
}

fn color_diff(a: [u8; 4], b: [u8; 4]) -> u32 {
    u32::from(a[0].abs_diff(b[0])) + u32::from(a[1].abs_diff(b[1])) + u32::from(a[2].abs_diff(b[2]))
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn mtoon_cel_shading_rim_matcap_and_outlines_render_on_vulkan() {
    const W: u32 = 768;
    const H: u32 = 512;
    let bg = Color::rgb(0.10, 0.12, 0.18);
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 4.0,
        near: 0.1,
        far: 20.0,
    };
    let mut fixture = MToonFixture::new(W, H, projection, bg);

    // Key directional light shining from upper-right-front toward the spheres.
    let key_dir = Vec3::new(-0.78, -0.35, -0.52).normalize();
    fixture.world.spawn((
        DirectionalLight {
            color: Color::rgb(1.0, 0.98, 0.94),
            intensity: 2.6,
            shadows_enabled: false,
        },
        GlobalTransform::from_transform(Transform {
            rotation: Quat::from_rotation_arc(Vec3::NEG_Z, key_dir),
            ..Default::default()
        }),
    ));
    fixture.world.spawn(AmbientLight {
        color: Color::rgb(0.18, 0.20, 0.26),
        intensity: 1.0,
    });

    let sphere = geometry::sphere(0.68, 48, 32).unwrap();
    let quad = geometry::quad(Vec2::new(0.85, 0.85)).unwrap();

    // 1. Top-left (-1.55, +0.95): Classic cel-shading + WorldCoordinates crisp dark navy outline.
    fixture.world.spawn((
        Mesh3d::from_mesh(Arc::clone(&sphere)),
        GlobalTransform::from_transform(Transform::from_translation(Vec3::new(-1.55, 0.95, -5.0))),
        InheritedVisibility::VISIBLE,
        mtoon_material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: Color::rgb(0.96, 0.78, 0.66),
            mtoon: Some(Box::new(MToonDescriptor {
                shade_color: LinearRgb::new(0.36, 0.24, 0.44),
                shading_shift: -0.05,
                shading_toony: 0.94,
                gi_equalization: 0.9,
                outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
                outline_width_factor: 0.055,
                outline_color: LinearRgb::new(0.05, 0.04, 0.12),
                outline_lighting_mix: 0.15,
                ..Default::default()
            })),
            ..Default::default()
        }),
    ));

    // 2. Top-right (+1.55, +0.95): Cel sphere with cyan Fresnel rim + golden MatCap + ScreenCoordinates outline.
    fixture.world.spawn((
        Mesh3d::from_mesh(Arc::clone(&sphere)),
        GlobalTransform::from_transform(Transform::from_translation(Vec3::new(1.55, 0.95, -5.0))),
        InheritedVisibility::VISIBLE,
        mtoon_material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: Color::rgb(0.28, 0.56, 0.86),
            mtoon: Some(Box::new(MToonDescriptor {
                shade_color: LinearRgb::new(0.10, 0.16, 0.36),
                shading_shift: 0.0,
                shading_toony: 0.90,
                gi_equalization: 0.85,
                matcap_color: LinearRgb::new(0.95, 0.88, 0.68),
                matcap_texture: Some(studio_matcap_texture()),
                parametric_rim_color: LinearRgb::new(0.15, 0.95, 1.0),
                parametric_rim_fresnel_power: 2.8,
                parametric_rim_lift: 0.08,
                rim_lighting_mix: 0.0,
                outline_width_mode: MToonOutlineWidthMode::ScreenCoordinates,
                outline_width_factor: 0.012,
                outline_color: LinearRgb::new(0.20, 0.03, 0.08),
                outline_lighting_mix: 0.0,
                ..Default::default()
            })),
            ..Default::default()
        }),
    ));

    // 3. Bottom-left (-1.55, -0.95): Negative-scale reflected sphere with vertical zero-width outline mask
    //    (full crisp outline on top half, smooth taper to exact zero on bottom half, ZERO spikes).
    fixture.world.spawn((
        Mesh3d::from_mesh(Arc::clone(&sphere)),
        GlobalTransform::from_transform(Transform {
            translation: Vec3::new(-1.55, -0.95, -5.0),
            scale: Vec3::new(-1.0, 1.0, 1.0),
            ..Default::default()
        }),
        InheritedVisibility::VISIBLE,
        mtoon_material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: Color::rgb(0.62, 0.88, 0.58),
            mtoon: Some(Box::new(MToonDescriptor {
                shade_color: LinearRgb::new(0.16, 0.36, 0.28),
                shading_shift: 0.0,
                shading_toony: 0.92,
                gi_equalization: 0.9,
                outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
                outline_width_factor: 0.065,
                outline_color: LinearRgb::new(0.03, 0.08, 0.05),
                outline_lighting_mix: 0.1,
                outline_width_texture: Some(tapered_outline_mask_texture()),
                ..Default::default()
            })),
            ..Default::default()
        }),
    ));

    // 4. Bottom-right (+1.55, -0.95): TransparentWithZWrite + render_queue_offset layering showcase.
    //    - Opaque backdrop core behind panels (z = -6.0)
    fixture.world.spawn((
        Mesh3d::from_mesh(geometry::sphere(0.45, 32, 24).unwrap()),
        GlobalTransform::from_transform(Transform::from_translation(Vec3::new(1.55, -0.95, -6.0))),
        InheritedVisibility::VISIBLE,
        mtoon_material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: Color::rgb(0.95, 0.90, 0.80),
            mtoon: Some(Box::new(MToonDescriptor {
                shade_color: LinearRgb::new(0.50, 0.44, 0.48),
                shading_toony: 0.92,
                outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
                outline_width_factor: 0.035,
                outline_color: LinearRgb::new(0.08, 0.06, 0.10),
                outline_lighting_mix: 0.0,
                ..Default::default()
            })),
            ..Default::default()
        }),
    ));
    //    - Nearer blue panel (z = -4.0, offset = -2) & farther red panel (z = -4.6, offset = +2):
    //      offset +2 MUST draw on top of offset -2 in their overlap!
    fixture.world.spawn((
        Mesh3d::from_mesh(Arc::clone(&quad)),
        GlobalTransform::from_transform(Transform::from_translation(Vec3::new(1.25, -0.78, -4.0))),
        InheritedVisibility::VISIBLE,
        mtoon_material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: Color::rgba(0.15, 0.45, 1.0, 0.78),
            alpha_mode: AlphaMode::Blend(BlendMode::Straight),
            mtoon: Some(Box::new(MToonDescriptor {
                shade_color: LinearRgb::new(0.12, 0.35, 0.92),
                render_queue_offset: -2,
                ..Default::default()
            })),
            ..Default::default()
        }),
    ));
    fixture.world.spawn((
        Mesh3d::from_mesh(Arc::clone(&quad)),
        GlobalTransform::from_transform(Transform::from_translation(Vec3::new(1.80, -0.82, -4.6))),
        InheritedVisibility::VISIBLE,
        mtoon_material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: Color::rgba(1.0, 0.22, 0.28, 0.78),
            alpha_mode: AlphaMode::Blend(BlendMode::Straight),
            mtoon: Some(Box::new(MToonDescriptor {
                shade_color: LinearRgb::new(0.90, 0.16, 0.22),
                render_queue_offset: 2,
                ..Default::default()
            })),
            ..Default::default()
        }),
    ));
    //    - TransparentWithZWrite emerald strip (z = -3.4) in front of a gold Transparent strip (z = -3.8):
    //      the Z-write strip occludes the gold strip behind it!
    fixture.world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::new(1.10, 0.34)).unwrap()),
        GlobalTransform::from_transform(Transform::from_translation(Vec3::new(1.55, -1.32, -3.4))),
        InheritedVisibility::VISIBLE,
        mtoon_material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: Color::rgba(0.10, 0.85, 0.65, 0.65),
            alpha_mode: AlphaMode::Blend(BlendMode::Straight),
            mtoon: Some(Box::new(MToonDescriptor {
                shade_color: LinearRgb::new(0.08, 0.72, 0.55),
                transparent_with_z_write: true,
                ..Default::default()
            })),
            ..Default::default()
        }),
    ));
    fixture.world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::new(0.42, 0.66)).unwrap()),
        GlobalTransform::from_transform(Transform::from_translation(Vec3::new(1.55, -1.32, -3.8))),
        InheritedVisibility::VISIBLE,
        mtoon_material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: Color::rgba(1.0, 0.82, 0.10, 0.90),
            alpha_mode: AlphaMode::Blend(BlendMode::Straight),
            mtoon: Some(Box::new(MToonDescriptor {
                shade_color: LinearRgb::new(0.95, 0.75, 0.08),
                ..Default::default()
            })),
            ..Default::default()
        }),
    ));

    let (pixels, passes) = fixture.render(MsaaSamples::X4);
    assert!(passes.contains(&PassId("3d.mtoon_outline")));
    assert!(passes.contains(&PassId("3d.transparent_z_write")));
    assert!(passes.contains(&PassId("3d.transparent")));

    if let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") {
        let dir = PathBuf::from(directory);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mtoon_showcase.png");
        write_rgba8_png(path, W, H, bytemuck::cast_slice(&pixels)).unwrap();
    }

    // World -> pixel helper for orthographic height = 4.0, width = 6.0 (aspect 1.5).
    let to_px = |wx: f32, wy: f32| -> (u32, u32) {
        let px = ((wx / 6.0 + 0.5) * W as f32).round() as u32;
        let py = ((0.5 - wy / 4.0) * H as f32).round() as u32;
        (px, py)
    };
    let bg_px = fixture.pixel(&pixels, 8, 8);

    // Verify Top-Left cel-shading bands & WorldCoordinates outline.
    let (tl_lit_x, tl_lit_y) = to_px(-1.55 + 0.25, 0.95 + 0.15);
    let (tl_shade_x, tl_shade_y) = to_px(-1.55 - 0.35, 0.95 - 0.20);
    let tl_lit = fixture.pixel(&pixels, tl_lit_x, tl_lit_y);
    let tl_shade = fixture.pixel(&pixels, tl_shade_x, tl_shade_y);
    assert!(
        tl_lit[0] > tl_shade[0].saturating_add(50) && tl_lit[1] > tl_shade[1].saturating_add(40),
        "expected distinct cel lit vs shade bands: lit={tl_lit:?} shade={tl_shade:?}"
    );
    let (tl_out_x, tl_out_y) = to_px(-1.55, 0.95 + 0.705);
    let tl_out = fixture.pixel(&pixels, tl_out_x, tl_out_y);
    assert!(
        tl_out[0] < bg_px[0] && tl_out[2] < bg_px[2],
        "expected dark WorldCoordinates outline above TL sphere: out={tl_out:?} bg={bg_px:?}"
    );

    // Verify Top-Right Fresnel rim + golden MatCap + ScreenCoordinates outline.
    let (tr_rim_x, tr_rim_y) = to_px(1.55 - 0.64, 0.95);
    let (tr_shade_x, tr_shade_y) = to_px(1.55 - 0.48, 0.95 - 0.22);
    let tr_rim = fixture.pixel(&pixels, tr_rim_x, tr_rim_y);
    let tr_shade = fixture.pixel(&pixels, tr_shade_x, tr_shade_y);
    assert!(
        tr_rim[1] > tr_shade[1].saturating_add(40) && tr_rim[2] > tr_shade[2].saturating_add(30),
        "expected visible cyan Fresnel rim on TR sphere: rim={tr_rim:?} shade={tr_shade:?}"
    );
    let (tr_matcap_x, tr_matcap_y) = to_px(1.55 + 0.15, 0.95 + 0.16);
    let (tr_lit_x, tr_lit_y) = to_px(1.55 + 0.28, 0.95 - 0.22);
    let tr_matcap = fixture.pixel(&pixels, tr_matcap_x, tr_matcap_y);
    let tr_lit = fixture.pixel(&pixels, tr_lit_x, tr_lit_y);
    assert!(
        tr_matcap[0] > tr_lit[0].saturating_add(50) && tr_matcap[1] > tr_lit[1].saturating_add(30),
        "expected warm golden MatCap highlight on TR sphere: matcap={tr_matcap:?} lit={tr_lit:?}"
    );
    let (tr_out_x, tr_out_y) = to_px(1.55, 0.95 + 0.70);
    let tr_out = fixture.pixel(&pixels, tr_out_x, tr_out_y);
    assert!(
        color_diff(tr_out, bg_px) > 12,
        "expected visible ScreenCoordinates outline on TR sphere: out={tr_out:?} bg={bg_px:?}"
    );

    // Verify Bottom-Left reflected sphere: body is lit green (not occluded by inverted front faces),
    // top silhouette has crisp outline, bottom silhouette tapers cleanly to ZERO width with zero spikes.
    let (bl_body_x, bl_body_y) = to_px(-1.55 + 0.20, -0.95 + 0.15);
    let bl_body = fixture.pixel(&pixels, bl_body_x, bl_body_y);
    assert!(
        bl_body[1] > 140 && bl_body[1] > bl_body[0],
        "reflected sphere body must not be covered by outline: {bl_body:?}"
    );
    let (bl_top_out_x, bl_top_out_y) = to_px(-1.55, -0.95 + 0.71);
    let bl_top_out = fixture.pixel(&pixels, bl_top_out_x, bl_top_out_y);
    assert!(
        bl_top_out[0] < bg_px[0] && bl_top_out[2] < bg_px[2],
        "expected dark outline at top of masked BL sphere: out={bl_top_out:?} bg={bg_px:?}"
    );
    // Just outside bottom pole (distance 0.71 > radius 0.68), width mask is 0 -> exact background!
    for dx_world in [-0.30_f32, -0.15, 0.0, 0.15, 0.30] {
        let dy_world = -(0.68_f32 * 0.68 - dx_world * dx_world).sqrt() - 0.035;
        let (x, y) = to_px(-1.55 + dx_world, -0.95 + dy_world);
        let px = fixture.pixel(&pixels, x, y);
        assert!(
            color_diff(px, bg_px) <= 4,
            "zero-width outline region must not emit spikes at ({x},{y}): got={px:?} bg={bg_px:?}"
        );
    }

    // Verify Bottom-Right render_queue_offset overlap (+2 red on top of -2 blue) and Z-write occlusion.
    let (ov_x, ov_y) = to_px(1.52, -0.80);
    let ov = fixture.pixel(&pixels, ov_x, ov_y);
    assert!(
        ov[0] > ov[2].saturating_add(40),
        "render_queue_offset +2 red must render over -2 blue: {ov:?}"
    );
    let (zw_x, zw_y) = to_px(1.55, -1.32);
    let zw = fixture.pixel(&pixels, zw_x, zw_y);
    assert!(
        zw[1] > zw[0].saturating_add(60),
        "TransparentWithZWrite emerald must depth-occlude yellow behind it: {zw:?}"
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn mtoon_transparent_with_z_write_excludes_oit_and_writes_depth() {
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 2.0,
        near: 0.1,
        far: 12.0,
    };
    let mut fixture = MToonFixture::new(64, 64, projection, Color::BLACK);
    fixture
        .world
        .insert_resource(TransparencyMode::WeightedBlendedOit);
    fixture.world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 1.0,
    });

    // Nearer TransparentWithZWrite green quad covering the left/center region (z = -3.0).
    fixture.world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::new(1.0, 1.6)).unwrap()),
        GlobalTransform::from_transform(Transform::from_translation(Vec3::new(-0.2, 0.0, -3.0))),
        InheritedVisibility::VISIBLE,
        mtoon_material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: Color::rgba(0.0, 1.0, 0.0, 0.5),
            alpha_mode: AlphaMode::Blend(BlendMode::Straight),
            mtoon: Some(Box::new(MToonDescriptor {
                transparent_with_z_write: true,
                ..Default::default()
            })),
            ..Default::default()
        }),
    ));
    // Farther OIT red quad covering the entire viewport (z = -5.0).
    fixture.world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::new(1.8, 1.6)).unwrap()),
        GlobalTransform::from_transform(Transform::from_translation(Vec3::new(0.0, 0.0, -5.0))),
        InheritedVisibility::VISIBLE,
        mtoon_material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: Color::rgba(1.0, 0.0, 0.0, 0.8),
            alpha_mode: AlphaMode::Blend(BlendMode::Straight),
            mtoon: Some(Box::new(MToonDescriptor::default())),
            ..Default::default()
        }),
    ));

    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        let (pixels, passes) = fixture.render(samples);
        assert!(passes.contains(&PassId("3d.transparent_z_write")));
        assert!(passes.contains(&PassId("3d.oit_accum")));

        // Overlap pixel (x = 24, y = 32): Z-write green occluded OIT red behind it -> zero red!
        let occluded = fixture.pixel(&pixels, 24, 32);
        assert!(
            occluded[0] <= 2 && occluded[1] > 100,
            "{samples:?}: TransparentWithZWrite must depth-reject OIT behind it: {occluded:?}"
        );
        // Uncovered right pixel (x = 54, y = 32): OIT red renders normally.
        let exposed = fixture.pixel(&pixels, 54, 32);
        assert!(
            exposed[0] > 150 && exposed[1] <= 2,
            "{samples:?}: exposed OIT quad must render red: {exposed:?}"
        );
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn mtoon_render_queue_offset_overrides_distance_sort_order() {
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 2.0,
        near: 0.1,
        far: 12.0,
    };
    let mut fixture = MToonFixture::new(64, 64, projection, Color::BLACK);
    fixture.world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 1.0,
    });

    let quad = geometry::quad(Vec2::new(1.5, 1.5)).unwrap();
    let far_red = fixture
        .world
        .spawn((
            Mesh3d::from_mesh(Arc::clone(&quad)),
            GlobalTransform::from_transform(Transform::from_translation(Vec3::NEG_Z * 5.0)),
            InheritedVisibility::VISIBLE,
        ))
        .id();
    let near_blue = fixture
        .world
        .spawn((
            Mesh3d::from_mesh(quad),
            GlobalTransform::from_transform(Transform::from_translation(Vec3::NEG_Z * 3.0)),
            InheritedVisibility::VISIBLE,
        ))
        .id();

    let panel = |color: Color, offset: i8| {
        mtoon_material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: color,
            alpha_mode: AlphaMode::Blend(BlendMode::Straight),
            mtoon: Some(Box::new(MToonDescriptor {
                render_queue_offset: offset,
                ..Default::default()
            })),
            ..Default::default()
        })
    };

    // Equal offsets (0, 0): standard back-to-front -> near blue draws on top of far red.
    fixture
        .world
        .entity_mut(far_red)
        .insert(panel(Color::rgba(1.0, 0.0, 0.0, 0.65), 0));
    fixture
        .world
        .entity_mut(near_blue)
        .insert(panel(Color::rgba(0.0, 0.0, 1.0, 0.65), 0));
    let (default_order, _) = fixture.render(MsaaSamples::Off);
    let px = fixture.pixel(&default_order, 32, 32);
    assert!(
        px[2] > px[0].saturating_add(50),
        "equal offset must sort back-to-front (blue on top): {px:?}"
    );

    // Far red gets +3, near blue gets -3: ascending primary key puts red on top of blue!
    for mode in [
        TransparencyMode::Sorted,
        TransparencyMode::WeightedBlendedOit,
    ] {
        fixture.world.insert_resource(mode);
        fixture
            .world
            .entity_mut(far_red)
            .insert(panel(Color::rgba(1.0, 0.0, 0.0, 0.65), 3));
        fixture
            .world
            .entity_mut(near_blue)
            .insert(panel(Color::rgba(0.0, 0.0, 1.0, 0.65), -3));
        let (overridden, passes) = fixture.render(MsaaSamples::Off);
        // No 0-offset OIT draws present -> pre-OIT split pass is skipped cleanly.
        assert!(!passes.contains(&PassId("3d.transparent_pre_oit")));
        let px = fixture.pixel(&overridden, 32, 32);
        assert!(
            px[0] > px[2].saturating_add(50),
            "{mode:?}: render_queue_offset +3 must render over -3: {px:?}"
        );
    }

    // Under WeightedBlendedOit, test (-3, 0), (0, +3), and (-3, 0, +3) strict ascending order!
    fixture
        .world
        .insert_resource(TransparencyMode::WeightedBlendedOit);
    let mid_green = fixture
        .world
        .spawn((
            Mesh3d::from_mesh(geometry::quad(Vec2::new(1.5, 1.5)).unwrap()),
            GlobalTransform::from_transform(Transform::from_translation(Vec3::NEG_Z * 4.0)),
            InheritedVisibility::VISIBLE,
            panel(Color::rgba(0.0, 1.0, 0.0, 0.72), 0),
        ))
        .id();

    // Case 1: (-3 near blue, 0 mid green) -> 0-offset OIT green MUST draw ON TOP OF -3 blue!
    fixture
        .world
        .entity_mut(far_red)
        .insert(InheritedVisibility::HIDDEN);
    fixture
        .world
        .entity_mut(near_blue)
        .insert(panel(Color::rgba(0.0, 0.0, 1.0, 0.72), -3));
    let (neg_and_oit, passes) = fixture.render(MsaaSamples::Off);
    let pre_idx = passes
        .iter()
        .position(|&p| p == PassId("3d.transparent_pre_oit"))
        .expect("pre-OIT pass scheduled when -3 coexists with OIT 0");
    let oit_idx = passes
        .iter()
        .position(|&p| p == PassId("3d.oit_accum"))
        .expect("OIT accum pass");
    assert!(pre_idx < oit_idx);
    let px = fixture.pixel(&neg_and_oit, 32, 32);
    assert!(
        px[1] > px[2].saturating_add(50),
        "OIT (0) green must render over pre-OIT (-3) blue: {px:?}"
    );

    // Case 2: (0 mid green, +3 far red) -> +3 red MUST draw ON TOP OF 0-offset OIT green,
    // and pre-OIT pass MUST be skipped when no negative offsets exist!
    fixture
        .world
        .entity_mut(near_blue)
        .insert(InheritedVisibility::HIDDEN);
    fixture.world.entity_mut(far_red).insert((
        InheritedVisibility::VISIBLE,
        panel(Color::rgba(1.0, 0.0, 0.0, 0.72), 3),
    ));
    let (oit_and_pos, passes) = fixture.render(MsaaSamples::Off);
    assert!(!passes.contains(&PassId("3d.transparent_pre_oit")));
    let px = fixture.pixel(&oit_and_pos, 32, 32);
    assert!(
        px[0] > px[1].saturating_add(50),
        "post-OIT (+3) red must render over OIT (0) green: {px:?}"
    );

    // Case 3: (-3 near blue, 0 mid green, +3 far red) -> exact ascending order: -3 < 0 < +3,
    // so red dominates green which dominates blue!
    fixture
        .world
        .entity_mut(near_blue)
        .insert(InheritedVisibility::VISIBLE);
    fixture
        .world
        .entity_mut(mid_green)
        .insert(InheritedVisibility::VISIBLE);
    let (all_three, passes) = fixture.render(MsaaSamples::Off);
    let pre_idx = passes
        .iter()
        .position(|&p| p == PassId("3d.transparent_pre_oit"))
        .unwrap();
    let oit_idx = passes
        .iter()
        .position(|&p| p == PassId("3d.oit_composite"))
        .unwrap();
    let post_idx = passes
        .iter()
        .position(|&p| p == PassId("3d.transparent"))
        .unwrap();
    assert!(pre_idx < oit_idx && oit_idx < post_idx);
    let px = fixture.pixel(&all_three, 32, 32);
    assert!(
        px[0] > px[1].saturating_add(35) && px[1] > px[2].saturating_add(15),
        "expected strict (-3 blue < 0 green < +3 red) compositing under OIT: {px:?}"
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn mtoon_screen_coordinates_outline_stays_constant_pixel_width_across_distance() {
    let projection = CameraProjection::Perspective {
        fov_y: std::f32::consts::FRAC_PI_3,
        near: 0.1,
        far: Some(50.0),
    };
    const OUTLINE_FACTOR: f32 = 0.03;

    // Verify analytical expected pixel width (~factor * viewport_height) across two distances
    // AND across two non-square viewport aspect ratios (192x128 landscape vs 128x256 portrait).
    for (width, height) in [(192_u32, 128_u32), (128_u32, 256_u32)] {
        let mut fixture = MToonFixture::new(width, height, projection, Color::BLACK);
        fixture.world.spawn(AmbientLight {
            color: Color::WHITE,
            intensity: 1.0,
        });

        let entity = fixture
            .world
            .spawn((
                Mesh3d::from_mesh(geometry::sphere(0.6, 48, 32).unwrap()),
                GlobalTransform::from_transform(Transform::from_translation(Vec3::NEG_Z * 3.0)),
                InheritedVisibility::VISIBLE,
                mtoon_material(Material3dDescriptor {
                    shading_model: ShadingModel3d::MToon,
                    base_color: Color::rgb(0.2, 0.8, 0.2),
                    mtoon: Some(Box::new(MToonDescriptor {
                        outline_width_mode: MToonOutlineWidthMode::ScreenCoordinates,
                        outline_width_factor: OUTLINE_FACTOR,
                        outline_color: LinearRgb::new(1.0, 0.0, 0.0),
                        outline_lighting_mix: 0.0,
                        ..Default::default()
                    })),
                    ..Default::default()
                }),
            ))
            .id();

        let count_outline_px = |pixels: &[[u8; 4]]| -> usize {
            let row = height / 2;
            (width / 2..width)
                .filter(|&x| {
                    let p = pixels[(row * width + x) as usize];
                    p[0] > 180 && p[1] < 20 && p[2] < 20
                })
                .count()
        };

        let (near_pixels, _) = fixture.render(MsaaSamples::Off);
        let near_width = count_outline_px(&near_pixels);

        fixture
            .world
            .entity_mut(entity)
            .insert(GlobalTransform::from_transform(
                Transform::from_translation(Vec3::NEG_Z * 6.0),
            ));
        let (far_pixels, _) = fixture.render(MsaaSamples::Off);
        let far_width = count_outline_px(&far_pixels);

        // `mesh.wesl` extrudes by `2.0 * width` in NDC height = `width * viewport_height` pixels.
        let expected = OUTLINE_FACTOR * height as f32;
        assert!(
            (near_width as f32 - expected).abs() <= 1.5
                && (far_width as f32 - expected).abs() <= 1.5
                && near_width.abs_diff(far_width) <= 1,
            "{width}x{height}: expected ScreenCoordinates outline ~{expected:.2}px across distance, got near={near_width} far={far_width}"
        );
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn mtoon_transparent_outline_never_writes_depth_when_z_write_disabled() {
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 2.0,
        near: 0.1,
        far: 12.0,
    };
    let mut fixture = MToonFixture::new(64, 64, projection, Color::BLACK);
    fixture.world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 1.0,
    });

    // Background bright red transparent quad covering the viewport (z = -5.0).
    fixture.world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::new(1.8, 1.8)).unwrap()),
        GlobalTransform::from_transform(Transform::from_translation(Vec3::NEG_Z * 5.0)),
        InheritedVisibility::VISIBLE,
        mtoon_material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: Color::rgba(1.0, 0.0, 0.0, 0.85),
            alpha_mode: AlphaMode::Blend(BlendMode::Straight),
            mtoon: Some(Box::new(MToonDescriptor::default())),
            ..Default::default()
        }),
    ));

    // Foreground closed transparent MToon sphere (transparent_with_z_write = false) with outline
    // enabled and alpha = 0.0 (z = -3.0): MUST NOT write depth or occlude the red quad behind it!
    let foreground = fixture
        .world
        .spawn((
            Mesh3d::from_mesh(geometry::sphere(0.45, 32, 24).unwrap()),
            GlobalTransform::from_transform(Transform::from_translation(Vec3::NEG_Z * 3.0)),
            InheritedVisibility::VISIBLE,
            mtoon_material(Material3dDescriptor {
                shading_model: ShadingModel3d::MToon,
                base_color: Color::rgba(0.0, 0.0, 1.0, 0.0),
                alpha_mode: AlphaMode::Blend(BlendMode::Straight),
                mtoon: Some(Box::new(MToonDescriptor {
                    transparent_with_z_write: false,
                    outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
                    outline_width_factor: 0.08,
                    outline_color: LinearRgb::new(0.0, 1.0, 0.0),
                    outline_lighting_mix: 0.0,
                    ..Default::default()
                })),
                ..Default::default()
            }),
        ))
        .id();

    for mode in [
        TransparencyMode::Sorted,
        TransparencyMode::WeightedBlendedOit,
    ] {
        fixture.world.insert_resource(mode);
        let (pixels, passes) = fixture.render(MsaaSamples::Off);
        // No opaque/mask outlines exist -> opaque `3d.mtoon_outline` pass MUST NOT run.
        assert!(!passes.contains(&PassId("3d.mtoon_outline")));
        // Both center of sphere (32, 32) and outline silhouette (48, 32) MUST show unoccluded red!
        for (x, y) in [(32, 32), (48, 32)] {
            let px = fixture.pixel(&pixels, x, y);
            assert!(
                px[0] > 180 && px[1] <= 3 && px[2] <= 3,
                "{mode:?}: alpha=0 transparent MToon outline must not occlude background at ({x},{y}): {px:?}"
            );
        }
    }

    // With alpha = 0.5, the green translucent outline renders visibly while blending over red.
    fixture
        .world
        .entity_mut(foreground)
        .insert(mtoon_material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: Color::rgba(0.0, 0.0, 1.0, 0.5),
            alpha_mode: AlphaMode::Blend(BlendMode::Straight),
            mtoon: Some(Box::new(MToonDescriptor {
                transparent_with_z_write: false,
                outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
                outline_width_factor: 0.08,
                outline_color: LinearRgb::new(0.0, 1.0, 0.0),
                outline_lighting_mix: 0.0,
                ..Default::default()
            })),
            ..Default::default()
        }));
    fixture.world.insert_resource(TransparencyMode::Sorted);
    let (pixels, _) = fixture.render(MsaaSamples::Off);
    let rim_px = fixture.pixel(&pixels, 48, 32);
    assert!(
        rim_px[0] > 80 && rim_px[1] > 80,
        "translucent MToon outline should blend green over background red: {rim_px:?}"
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn mtoon_indirect_outline_respects_gpu_culling_and_multimesh_lods() {
    const SIDE: u32 = 128;
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 4.0,
        near: 0.1,
        far: 40.0,
    };
    let mut fixture = MToonFixture::new(SIDE, SIDE, projection, Color::BLACK);
    fixture.world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 1.0,
    });
    // Enable GPU-driven indirect culling with a high subpixel threshold so tiny instances cull.
    let mut gpu_driven = GpuDrivenConfig::new(GpuDrivenMode::Indirect);
    gpu_driven.min_screen_pixels = 24.0;
    fixture.world.insert_resource(gpu_driven);

    // LOD0 = large sphere (radius 0.90), LOD1 = small sphere (radius 0.30).
    let lod0 = geometry::sphere(0.90, 32, 24).unwrap();
    let lod1 = geometry::sphere(0.30, 24, 16).unwrap();

    // Instance 0 (left, x = -1.0, z = -10.0): beyond LOD1 min_distance=4.0 -> GPU selects LOD1!
    // Instance 1 (right, x = +1.0, z = -10.0, scale = 0.03): projected < 24px -> GPU culls it!
    let mut multi = MultiMesh3d::from_mesh(
        lod0,
        MultiMesh3dInstances::new(vec![
            MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(-1.0, 0.0, -10.0)),
                ..Default::default()
            },
            MultiMesh3dInstance {
                transform: Affine3A::from_scale_rotation_translation(
                    Vec3::splat(0.03),
                    Quat::IDENTITY,
                    Vec3::new(1.0, 0.0, -10.0),
                ),
                ..Default::default()
            },
        ])
        .unwrap(),
    );
    multi.lods = vec![MultiMeshLod3d {
        mesh: lod1.into(),
        min_distance: 4.0,
        max_screen_fraction: None,
    }];
    fixture.world.spawn((
        multi,
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
        mtoon_material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: Color::rgb(0.1, 0.9, 0.2),
            mtoon: Some(Box::new(MToonDescriptor {
                outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
                outline_width_factor: 0.12,
                outline_color: LinearRgb::new(1.0, 0.0, 0.0),
                outline_lighting_mix: 0.0,
                ..Default::default()
            })),
            ..Default::default()
        }),
    ));

    let (pixels, passes) = fixture.render(MsaaSamples::Off);
    assert!(passes.contains(&PassId("3d.cull_main")));
    assert!(passes.contains(&PassId("3d.mtoon_outline")));

    let to_px = |wx: f32, wy: f32| -> (u32, u32) {
        let px = ((wx / 4.0 + 0.5) * SIDE as f32).round() as u32;
        let py = ((0.5 - wy / 4.0) * SIDE as f32).round() as u32;
        (px, py)
    };

    // Left instance drew LOD1 (radius 0.30 + 0.12 outline = 0.42):
    // - Center (-1.0, 0.0) is green body.
    let (cx, cy) = to_px(-1.0, 0.0);
    let center = fixture.pixel(&pixels, cx, cy);
    assert!(
        center[1] > 200 && center[0] < 110,
        "expected green LOD1 body at center: {center:?}"
    );
    // - Just outside LOD1 body (-1.0 + 0.36, 0.0) is red LOD1 outline!
    let (ox, oy) = to_px(-1.0 + 0.36, 0.0);
    let lod1_outline = fixture.pixel(&pixels, ox, oy);
    assert!(
        lod1_outline[0] > 180 && lod1_outline[1] < 40,
        "expected red indirect LOD1 outline at r=0.36: {lod1_outline:?}"
    );
    // - Where mismatched LOD0 outline would appear (-1.0 + 0.95, 0.0) MUST be pure black!
    let (lx, ly) = to_px(-1.0 + 0.95, 0.0);
    let lod0_halo = fixture.pixel(&pixels, lx, ly);
    assert_eq!(
        lod0_halo,
        [0, 0, 0, 255],
        "indirect MToon outline must not draw stale LOD0 outline: {lod0_halo:?}"
    );

    // Right tiny instance (x = +1.0) was GPU-culled -> ZERO outline pixels at (+1.0, 0.0)!
    let (rx, ry) = to_px(1.0, 0.0);
    for dx in -4_i32..=4 {
        for dy in -4_i32..=4 {
            let p = fixture.pixel(&pixels, (rx as i32 + dx) as u32, (ry as i32 + dy) as u32);
            assert_eq!(
                p,
                [0, 0, 0, 255],
                "GPU-culled MToon instance must not emit any outline pixels: {p:?}"
            );
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn mtoon_transparent_feature_hook_reads_shared_texture_and_z_write_updates_scene_color() {
    const CUSTOM_KEY: GraphResourceKey = GraphResourceKey::new("test.mtoon", "shared_mask");

    struct TransparentHookFeature {
        transparent_reads: Arc<AtomicUsize>,
    }

    impl RenderFeature3d for TransparentHookFeature {
        fn descriptor(&self) -> FeatureDescriptor {
            FeatureDescriptor {
                shared_writes: &[FeatureTextureWrite {
                    key: CUSTOM_KEY,
                    hook: FeatureHook::Compute,
                }],
                shared_reads: &[FeatureTextureRead {
                    key: CUSTOM_KEY,
                    hook: FeatureHook::Transparent,
                    optional: false,
                }],
                ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
            }
        }

        fn texture_descriptor(
            &self,
            view: &ExtractedView,
            key: GraphResourceKey,
        ) -> Option<PooledTextureDescriptor> {
            (key == CUSTOM_KEY).then(|| {
                PooledTextureDescriptor::target(
                    view.viewport.extent(),
                    wgpu::TextureFormat::Rgba16Float,
                )
            })
        }

        fn prepare_pass_inputs(
            &mut self,
            hook: FeatureHook,
            _gpu: &mut RenderFeature3dPrepare<'_, '_>,
            board: &mut ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            if hook == FeatureHook::Transparent {
                board.read(CUSTOM_KEY)?;
                self.transparent_reads.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        }
    }

    let reads = Arc::new(AtomicUsize::new(0));
    let mut pass = Gpu3dPass::default();
    pass.register_feature(TransparentHookFeature {
        transparent_reads: Arc::clone(&reads),
    });

    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 2.0,
        near: 0.1,
        far: 12.0,
    };
    let mut fixture = MToonFixture::with_pass(64, 64, projection, Color::BLACK, pass);
    fixture.world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 1.0,
    });
    fixture
        .world
        .insert_resource(TransparencyMode::WeightedBlendedOit);

    // 1. ZWrite-only scene: FeatureHook::Transparent MUST succeed on 3d.transparent_z_write once.
    fixture.world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::new(1.6, 1.6)).unwrap()),
        GlobalTransform::from_transform(Transform::from_translation(Vec3::NEG_Z * 4.0)),
        InheritedVisibility::VISIBLE,
        mtoon_material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            base_color: Color::rgba(0.0, 0.95, 0.1, 0.9),
            alpha_mode: AlphaMode::Blend(BlendMode::Straight),
            mtoon: Some(Box::new(MToonDescriptor {
                transparent_with_z_write: true,
                ..Default::default()
            })),
            ..Default::default()
        }),
    ));

    let (_, passes) = fixture.render(MsaaSamples::Off);
    assert!(passes.contains(&PassId("3d.transparent_z_write")));
    assert_eq!(reads.swap(0, Ordering::Relaxed), 1);

    // 2. Mixed scene with TransparentWithZWrite + refractive stock glass (always enabled)
    //    and custom transparent scene_color_image sampler (under shader-reflect):
    //    - FeatureHook::Transparent runs ONCE and reads CUSTOM_KEY cleanly.
    //    - Transparent consumer MUST see the green TransparentWithZWrite surface (not black)!
    #[cfg(feature = "shader-reflect")]
    {
        let sampler_shader = ShaderMaterial3d::from_wgsl_with_options(
            r#"
fn lighting_custom(input: LightingCustomInput) -> vec3f {
    return textureSampleLevel(scene_color_image, scene_color_sampler, input.screen_uv, 0.0).rgb;
}
"#,
            Material3dOptions {
                tier: MaterialLayoutTier::UnlitCustom,
                uses_scene_color: true,
                ..Default::default()
            },
        )
        .unwrap();
        fixture.world.spawn((
            Mesh3d::from_mesh(geometry::quad(Vec2::new(1.0, 1.0)).unwrap()),
            GlobalTransform::from_transform(Transform::from_translation(Vec3::NEG_Z * 2.5)),
            InheritedVisibility::VISIBLE,
            StandardMaterial::from_asset(Arc::new(
                Material3dAsset::new(Material3dDescriptor {
                    base_color: Color::rgba(1.0, 1.0, 1.0, 1.0),
                    alpha_mode: AlphaMode::Blend(BlendMode::Straight),
                    ..Default::default()
                })
                .unwrap(),
            )),
            sampler_shader,
        ));

        for samples in [MsaaSamples::Off, MsaaSamples::X4] {
            let (pixels, passes) = fixture.render(samples);
            assert_eq!(reads.swap(0, Ordering::Relaxed), 1);
            if samples == MsaaSamples::Off {
                assert!(passes.contains(&PassId("3d.post_z_write_scene_color_copy")));
            }
            let px = fixture.pixel(&pixels, 32, 32);
            assert!(
                px[1] > 180 && px[0] < 40,
                "{samples:?}: scene_color_image in transparent pass must include TransparentWithZWrite green: {px:?}"
            );
        }
    }
    #[cfg(not(feature = "shader-reflect"))]
    {
        // Stock transmission glass refracts the scene_color snapshot produced after ZWrite.
        fixture.world.spawn((
            Mesh3d::from_mesh(geometry::quad(Vec2::new(1.0, 1.0)).unwrap()),
            GlobalTransform::from_transform(Transform::from_translation(Vec3::NEG_Z * 2.5)),
            InheritedVisibility::VISIBLE,
            StandardMaterial::from_asset(Arc::new(
                Material3dAsset::new(Material3dDescriptor {
                    base_color: Color::WHITE,
                    roughness: 0.0,
                    transmission_factor: 1.0,
                    ior: 1.0,
                    ..Default::default()
                })
                .unwrap(),
            )),
        ));
        for samples in [MsaaSamples::Off, MsaaSamples::X4] {
            let (pixels, _) = fixture.render(samples);
            assert_eq!(reads.swap(0, Ordering::Relaxed), 1);
            let px = fixture.pixel(&pixels, 32, 32);
            assert!(
                px[1] > 120 && px[0] < 60,
                "{samples:?}: stock transmission must see TransparentWithZWrite green: {px:?}"
            );
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn mtoon_animated_parameter_overrides_reuse_gpu_buffer_and_bind_group() {
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 2.0,
        near: 0.1,
        far: 12.0,
    };
    let mut fixture = MToonFixture::new(64, 64, projection, Color::BLACK);
    fixture.world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 1.0,
    });

    let color_override = |color: Color| {
        let mut overrides = MaterialParameterOverrides::default();
        overrides
            .set(
                MaterialAnimationTarget::BaseColor,
                MaterialParameterValue::Color(color),
            )
            .unwrap();
        overrides
    };

    let entity = fixture
        .world
        .spawn((
            Mesh3d::from_mesh(geometry::quad(Vec2::new(1.5, 1.5)).unwrap()),
            GlobalTransform::from_transform(Transform::from_translation(Vec3::NEG_Z * 3.0)),
            InheritedVisibility::VISIBLE,
            mtoon_material(Material3dDescriptor {
                shading_model: ShadingModel3d::MToon,
                base_color: Color::WHITE,
                mtoon: Some(Box::new(MToonDescriptor::default())),
                ..Default::default()
            }),
            color_override(Color::rgb(1.0, 0.0, 0.0)),
        ))
        .id();

    // Warm up frame 0 (initial uniform buffer + bind group creation).
    let (warm_px, _, _) = fixture.render_with_report(MsaaSamples::Off);
    let p0 = fixture.pixel(&warm_px, 32, 32);
    assert!(
        p0[0] > 200 && p0[1] < 10 && p0[2] < 10,
        "frame 0 red: {p0:?}"
    );

    // Animate base_color every frame across frames 1..=4: MUST create 0 new GPU buffers and
    // 0 new bind groups while updating the rendered output in place!
    let frames = [
        (Color::rgb(0.0, 1.0, 0.0), [0_u8, 200, 0]),
        (Color::rgb(0.0, 0.0, 1.0), [0_u8, 0, 200]),
        (Color::rgb(1.0, 1.0, 0.0), [200_u8, 200, 0]),
        (Color::rgb(0.0, 1.0, 1.0), [0_u8, 200, 200]),
    ];
    for (step, (color, min_rgb)) in frames.into_iter().enumerate() {
        fixture
            .world
            .entity_mut(entity)
            .insert(color_override(color));
        let (pixels, report, _) = fixture.render_with_report(MsaaSamples::Off);
        assert_eq!(
            report.work.created_buffer_calls, 0,
            "animated MToon frame {step} allocated a new GPU buffer"
        );
        assert_eq!(
            report.work.created_other_bind_group_calls, 0,
            "animated MToon frame {step} allocated a new GPU bind group"
        );
        let px = fixture.pixel(&pixels, 32, 32);
        for c in 0..3 {
            if min_rgb[c] > 0 {
                assert!(px[c] >= min_rgb[c], "frame {step} channel {c}: {px:?}");
            } else {
                assert!(px[c] <= 10, "frame {step} channel {c}: {px:?}");
            }
        }
    }
}
